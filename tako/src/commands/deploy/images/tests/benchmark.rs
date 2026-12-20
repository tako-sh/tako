//! See BENCHMARKS.md for the isolated builder setup and interpretation.
use super::*;
use std::fs;
use std::time::Instant;
use tako_compose::image_bundle::transfer;

fn fixture(root: &Path, case: &str) -> (BuildAdapter, &'static str, &'static str) {
    let write = |file: &str, contents: &str| fs::write(root.join(file), contents).unwrap();
    fs::create_dir(root.join("public")).unwrap();
    write("public/marker", "runtime asset");
    if matches!(case, "large" | "compose") {
        // Model an already compressed asset. Keep its bytes fixed across rebuilds.
        let mut bytes = vec![0; 192 * 1024 * 1024];
        getrandom::fill(&mut bytes).unwrap();
        fs::write(root.join("public/asset"), bytes).unwrap();
    }
    match case {
        "go" | "large" => {
            write("tako.toml", "runtime = 'go'");
            write("go.mod", "module example.org/bench\n\ngo 1.24\n");
            write("go.sum", "");
            (
                BuildAdapter::Go,
                "main.go",
                r#"package main
import ("fmt"; "net/http")
func main() { fmt.Println(http.StatusOK, "original") }
"#,
            )
        }
        "rust" => {
            write("tako.toml", "runtime = 'rust'");
            write(
                "Cargo.toml",
                "[package]\nname='bench'\nversion='0.1.0'\nedition='2021'\n",
            );
            write(
                "Cargo.lock",
                "version = 4\n[[package]]\nname='bench'\nversion='0.1.0'\n",
            );
            fs::create_dir(root.join("src")).unwrap();
            (
                BuildAdapter::Rust,
                "src/main.rs",
                r#"fn main() { println!("original"); }"#,
            )
        }
        "bun-program" | "bun-embedded" => {
            // No native dependencies in this fixture. Use the provider image
            // directly so an OS package update cannot affect the comparison.
            let (version, builder) = if case == "bun-program" {
                (
                    "1.5.0",
                    "oven/bun:1.5.0@sha256:01967713f1169462f5d7a800801b3371a1061262bb44b9425a9049cee5d8eed8",
                )
            } else {
                ("1.4.5", "oven/bun:1.4.5")
            };
            write(
                "tako.toml",
                &format!(
                    "runtime = 'bun@{version}'\ncompile = true\nstart = ['bun', 'index.ts']\n[build]\ninstall = false\nbuilder_image = '{builder}'"
                ),
            );
            (BuildAdapter::Bun, "index.ts", "console.log('original');")
        }
        "bun" => {
            write("tako.toml", "runtime = 'bun'\nstart = ['bun', 'index.ts']");
            write(
                "package.json",
                r#"{"name":"bench","private":true,"dependencies":{"ms":"2.1.3"}}"#,
            );
            write(
                "bun.lock",
                r#"{
              "lockfileVersion":2, "configVersion":1,
              "workspaces":{"":{"name":"bench","dependencies":{"ms":"2.1.3"}}},
              "packages":{"ms":["ms@2.1.3","",{},"sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA=="]}
            }"#,
            );
            (
                BuildAdapter::Bun,
                "index.ts",
                "import ms from 'ms'; console.log('original', ms(2000));",
            )
        }
        "compose" => {
            write("tako.toml", "[compose]\nfile = 'compose.yaml'");
            write(
                "compose.yaml",
                "services:\n  web:\n    build: .\n    expose: ['8080']\n  worker:\n    build: {context: ., dockerfile: worker.Dockerfile}\n",
            );
            for service in ["web", "worker"] {
                let file = if service == "web" {
                    "Dockerfile"
                } else {
                    "worker.Dockerfile"
                };
                write(
                    file,
                    &format!(
                        "FROM alpine:3.22\nCOPY public /public\nCOPY {service} /entry\nCMD [\"sh\", \"/entry\"]\n"
                    ),
                );
            }
            write("worker", "echo worker");
            (BuildAdapter::Unknown, "web", "echo original")
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
#[ignore = "requires an isolated Docker builder with Buildx and Compose"]
async fn benchmark_release_images() {
    let platform = match std::env::consts::ARCH {
        "aarch64" => "linux/arm64",
        "x86_64" => "linux/amd64",
        _ => panic!("Unsupported builder architecture"),
    };
    let cases =
        std::env::var("TAKO_BENCH_CASES").unwrap_or_else(|_| "go,bun,rust,large,compose".into());
    for case in cases.split(',') {
        let project = TempDir::new().unwrap();
        let app = project.path();
        let (adapter, main, source) = fixture(app, case);
        fs::write(app.join(main), source).unwrap();
        let mut cache = Default::default();
        for phase in ["first", "unchanged", "edit"] {
            if phase == "edit" {
                fs::write(app.join(main), source.replace("original", "edited")).unwrap();
            }
            let groups = super::super::super::task_tree::build_image_target_groups(
                &[("local".into(), platform.into())],
                false,
            );
            let start = Instant::now();
            let built = prepare_build_phase(
                app.into(),
                app.into(),
                app.into(),
                "bench".into(),
                "production".into(),
                TakoToml::load_from_dir(app).unwrap(),
                adapter.id().into(),
                adapter,
                Default::default(),
                groups,
                None,
                None,
            )
            .await
            .unwrap();
            let elapsed = start.elapsed();
            let stage = &built.images_by_platform[platform];
            let upload =
                transfer::prepare_with_cache(stage, "bench/production", &built.version, &cache)
                    .unwrap();
            let images = fs::read_dir(stage.join("images"))
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().len())
                .sum::<u64>();
            let mut sent = upload.header.len() as u64;
            for image in upload.images {
                sent += tokio::io::copy(&mut image.into_reader(), &mut tokio::io::sink())
                    .await
                    .unwrap();
            }
            assert_eq!(sent, upload.size);
            if matches!(case, "large" | "compose") && phase != "first" {
                assert!(sent < 192 * 1024 * 1024, "unchanged asset was sent again");
            }
            if case == "bun-program" && phase == "edit" {
                // Bun is the largest layer in this dependency-free image.
                assert!(sent < *cache.values().max().unwrap(), "Bun was sent again");
            }
            cache = transfer::cached_layers(stage).unwrap();
            println!(
                "release-bench {case} {phase} {} {images} {} {sent}",
                elapsed.as_millis(),
                upload.expanded_size
            );
        }
    }
}
