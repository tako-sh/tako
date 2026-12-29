//! Run with TAKO_POSTGRES_IMAGE set to a locally built image, or pull the pinned one.
use std::{fs, path::PathBuf, process::Command, time::Duration};
use tako_db::{
    Binding, DatabaseHost, Home, HostConfig, Migration, generate_token, hash_token,
    http::{self, Access},
    postgres,
};
use tokio::net::TcpListener;
use tokio_postgres::NoTls;

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let Ok(data) = fs::read(self.0.join("postgres/cluster.json")) else {
            return;
        };
        let saved: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let name = saved["container"].as_str().unwrap();
        assert!(name.starts_with("tako-pg-"));
        let runtime = saved["runtime"].as_str().unwrap();
        for args in [vec!["rm", "-f", name], vec!["volume", "rm", name]] {
            let _ = Command::new(runtime).args(args).output();
        }
    }
}

async fn listen(host: &DatabaseHost, access: Access) -> std::net::SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = l.local_addr().unwrap();
    tokio::spawn(http::serve(host.clone(), l, access));
    address
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts a disposable PostgreSQL 19 container and uses Bun"]
async fn native_postgres() -> anyhow::Result<()> {
    assert!(
        std::env::var_os("TAKO_POSTGRES_URL").is_none()
            && std::env::var_os("TAKO_POSTGRES_ROOT").is_none(),
        "test uses a disposable container"
    );
    let root = tempfile::tempdir()?;
    let _cleanup = Cleanup(root.path().to_owned());
    let path = root.path().join("databases/shop/database.pg");
    fs::create_dir_all(path.parent().unwrap())?;
    let host = DatabaseHost::new(HostConfig::default());
    let id = host.register_local(path.clone())?;
    let token = generate_token();
    let binding = |home| Binding {
        token_hash: hash_token(&token),
        database: id.clone(),
        home,
    };
    host.set_bindings("shop/production", vec![binding(Home::Local)]);
    let address = listen(&host, Access::Apps).await;
    let url = |addr| format!("postgresql://tako:{token}@{addr}/tako?sslmode=disable");
    let migrations = vec![Migration {
        name: "001_orders.sql".into(),
        sql: "CREATE TABLE orders (
                  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                  value jsonb NOT NULL
              );
              INSERT INTO orders(value) VALUES ('{}');"
            .into(),
    }];
    assert_eq!(
        host.migrate(&id, "shop".into(), migrations.clone(), true)
            .await?
            .pending
            .len(),
        1
    );
    assert_eq!(
        host.migrate(&id, "shop".into(), migrations.clone(), false)
            .await?
            .applied
            .len(),
        1
    );
    let mut bad = migrations.clone();
    bad.push(Migration {
        name: "002_bad.sql".into(),
        sql: "DROP TABLE orders; COMMIT; SELECT 1/0".into(),
    });
    assert!(host.migrate(&id, "shop".into(), bad, false).await.is_err());
    assert!(
        host.migrate(&id, "shop".into(), migrations, false)
            .await?
            .applied
            .is_empty()
    );
    assert!(
        tokio_postgres::connect(&url(address).replace(&token, "bad"), NoTls)
            .await
            .is_err()
    );
    let (client, conn) = tokio_postgres::connect(&url(address), NoTls).await?;
    tokio::spawn(conn);
    assert!(client.batch_execute("CREATE ROLE forbidden").await.is_err());
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM orders", &[])
            .await?
            .get::<_, i64>(0),
        1
    );
    // Exercise the deployed path too. Bun connects to the SDK's loopback
    // relay, which can reach only its deployment's private Unix socket.
    let listen_app = |app: &str| -> std::io::Result<PathBuf> {
        let socket = root.path().join(format!("{app}.sock"));
        let listener = tokio::net::UnixListener::bind(&socket)?;
        tokio::spawn(http::serve_app(
            host.clone(),
            listener,
            format!("{app}/production"),
        ));
        Ok(socket)
    };
    let status = Command::new("bun")
        .env("TEST_TOKEN", &token)
        .env("TEST_SOCKET", listen_app("shop")?)
        .env("OTHER_SOCKET", listen_app("other")?)
        .arg("-e")
        .arg(
            r#"
        import { SQL } from "bun";
        import { createDbBag } from "../sdk/javascript/src/db.ts";
        import { listen } from "../sdk/javascript/src/tako/database-relay.ts";
        function connect(socket) {
          const main = { url: listen(socket), authToken: process.env.TEST_TOKEN };
          return new SQL(createDbBag(() => ({ main })).main.url);
        }
        const other = connect(process.env.OTHER_SOCKET);
        const denied = await other`SELECT 1`.then(() => false, () => true);
        await other.close();
        if (!denied) throw new Error("Token accepted on another deployment's socket");
        const db = connect(process.env.TEST_SOCKET);
        const [row] = await db`INSERT INTO orders(value) VALUES (${{n:42}}::jsonb) RETURNING value`;
        if (row.value.n !== 42) throw new Error("JSONB mismatch");
        await db.close();
    "#,
        )
        .status()?;
    assert!(status.success());
    let peer = listen(
        &host,
        Access::Peers {
            allow: std::sync::Arc::new(|ip| ip.is_loopback()),
        },
    )
    .await;
    let forward = DatabaseHost::new(HostConfig::default());
    let key = generate_token();
    forward.set_bindings(
        "shop/production",
        vec![binding(Home::Remote {
            alternates: vec![],
            upstream: peer,
            key: key.clone(),
        })],
    );
    let edge = listen(&forward, Access::Apps).await;
    assert!(tokio_postgres::connect(&url(edge), NoTls).await.is_err());
    host.set_remote_grants("shop/production", [id.clone()].into(), &key);
    let (remote, conn) = tokio_postgres::connect(&url(edge), NoTls).await?;
    tokio::spawn(conn);
    assert_eq!(
        remote
            .query_one("SELECT count(*) FROM orders", &[])
            .await?
            .get::<_, i64>(0),
        2
    );
    host.set_remote_grants("shop/production", Default::default(), "");
    tokio::time::timeout(Duration::from_secs(3), async {
        while !remote.is_closed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let dest = root.path().join("shop.dump");
    host.export(&id, &dest).await?;
    assert!(host.size_bytes(&id).unwrap() > 0);
    let pause = host.pause(&id, "restore").await?;
    postgres::replace(&path, None, None, &[]).map_err(anyhow::Error::msg)?;
    drop(pause);
    assert!(
        host.admin_query(&id, "SELECT * FROM orders".into(), 10)
            .await
            .is_err()
    );
    let pause = host.pause(&id, "restore").await?;
    postgres::replace(&path, Some(&dest), None, &[]).map_err(anyhow::Error::msg)?;
    drop(pause);
    assert_eq!(
        host.admin_query(&id, "SELECT * FROM orders".into(), 10)
            .await?
            .rows
            .len(),
        2
    );
    // A container can be removed during an upgrade. Its volume must
    // survive, and the next provisioning call must reuse the original data.
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(root.path().join("postgres/cluster.json"))?)?;
    let runtime = saved["runtime"].as_str().unwrap();
    let name = saved["container"].as_str().unwrap();
    assert!(name.starts_with("tako-pg-"));
    let discard_container = || -> anyhow::Result<()> {
        assert!(
            Command::new(runtime)
                .args(["rm", "-f", name])
                .status()?
                .success()
        );
        Ok(())
    };
    discard_container()?;
    let other = root.path().join("databases/other/database.pg");
    fs::create_dir_all(other.parent().unwrap())?;
    postgres::create(&other).map_err(anyhow::Error::msg)?;
    assert_eq!(
        host.admin_query(&id, "SELECT * FROM orders".into(), 10)
            .await?
            .rows
            .len(),
        2
    );
    host.unregister(&id).await?;
    postgres::delete(&path).map_err(anyhow::Error::msg)?;
    postgres::delete(&other).map_err(anyhow::Error::msg)?;

    // Metadata without its volume must never be treated as a fresh cluster.
    discard_container()?;
    assert!(
        Command::new(runtime)
            .args(["volume", "rm", name])
            .status()?
            .success()
    );
    let missing = root.path().join("databases/missing/database.pg");
    fs::create_dir_all(missing.parent().unwrap())?;
    assert!(
        postgres::create(&missing)
            .unwrap_err()
            .contains("Restore the original volume")
    );
    assert!(!missing.exists());
    assert!(
        !Command::new(runtime)
            .args(["volume", "inspect", name])
            .output()?
            .status
            .success()
    );
    Ok(())
}
