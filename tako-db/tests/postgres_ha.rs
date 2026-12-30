//! Use TAKO_TEST_SQL_GATEWAY=1 with scripts/postgres-ha/drill.py.
use std::{fs, time::Duration};
use tako_db::{
    Binding, DatabaseHost, Home, HostConfig, generate_token, hash_token,
    http::{self, Access},
    postgres,
};
use tokio::net::TcpListener;
use tokio_postgres::NoTls;

async fn listen(host: &DatabaseHost, access: Access) -> std::net::SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = l.local_addr().unwrap();
    tokio::spawn(http::serve(host.clone(), l, access));
    address
}

/// All three gateways share a Patroni writer, no filesystem or agent state.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a disposable PostgreSQL 19 TAKO_POSTGRES_URL and TAKO_POSTGRES_GATEWAY_PASSWORD"]
async fn ha_gateway_reconnects_without_home_and_enforces_revocation() -> anyhow::Result<()> {
    let gateway = postgres::ha::Gateway::configured()?.expect("HA profile");
    let root = tempfile::tempdir()?;
    let path = root.path().join("shop.pg");
    postgres::create(&path).map_err(anyhow::Error::msg)?;
    let db = tako_db::DatabaseId::parse("shop").unwrap();
    let key = generate_token();
    let app = "orders/production";
    let owner = generate_token();
    let grant = postgres::ha::Grant {
        path: path.clone(),
        database: db.clone(),
        scope: app.into(),
        key: key.clone(),
    };
    gateway.publish(&owner, vec![grant])?;
    let token = generate_token();
    let client_host = DatabaseHost::new(HostConfig::default());
    let standby = DatabaseHost::new(HostConfig::default());
    standby.set_gateway(Some(gateway.clone()))?;
    let second = listen(
        &standby,
        Access::Peers {
            allow: std::sync::Arc::new(|ip| ip.is_loopback()),
        },
    )
    .await;
    let gone = TcpListener::bind("127.0.0.1:0").await?;
    let home = gone.local_addr()?;
    drop(gone);
    let endpoint = listen(&client_host, Access::Apps).await;
    let connect = |key: &str, scope: &str| {
        client_host.set_bindings(
            scope,
            vec![Binding {
                token_hash: hash_token(&token),
                database: db.clone(),
                home: Home::Remote {
                    upstream: home,
                    alternates: vec![second],
                    key: key.into(),
                },
            }],
        );
        format!("postgresql://tako:{token}@{endpoint}/tako?sslmode=disable")
    };
    assert!(
        tokio_postgres::connect(&connect(&generate_token(), app), NoTls)
            .await
            .is_err()
    );
    assert!(
        tokio_postgres::connect(&connect(&key, "other/production"), NoTls)
            .await
            .is_err()
    );
    let url = connect(&key, app);
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await?;
    let conn = tokio::spawn(conn);
    client
        .batch_execute("CREATE TABLE orders(id int); INSERT INTO orders VALUES (42)")
        .await?;
    // The optional three-host drill stops the primary, its router and
    // its etcd voter once this app write has been acknowledged.
    let (second_client, second_conn) =
        if let Some(marker) = std::env::var_os("TAKO_TEST_FAILOVER_MARKER") {
            fs::write(marker, b"committed")?;
            tokio::time::timeout(Duration::from_secs(60), async {
                while !client.is_closed() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                loop {
                    if let Ok(pair) = tokio_postgres::connect(&url, NoTls).await {
                        break pair;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await?
        } else {
            tokio_postgres::connect(&url, NoTls).await?
        };
    let second_conn = tokio::spawn(second_conn);
    assert_eq!(
        second_client
            .query_one("SELECT id FROM orders", &[])
            .await?
            .get::<_, i32>(0),
        42
    );
    second_client
        .batch_execute("INSERT INTO orders VALUES (43)")
        .await?;
    gateway.publish(&owner, vec![])?;
    postgres::ha::disconnect(path.clone()).await?;
    assert!(
        second_client
            .batch_execute("INSERT INTO orders VALUES (44)")
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), second_conn)
            .await??
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), conn)
            .await??
            .is_err()
    );
    assert!(tokio_postgres::connect(&url, NoTls).await.is_err());
    postgres::delete(&path).map_err(anyhow::Error::msg)?;
    Ok(())
}
