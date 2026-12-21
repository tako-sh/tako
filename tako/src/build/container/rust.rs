// Cache downloaded dependencies only. Build and install all selected
// binaries in one layer so the intermediate target directory is never saved.
pub(super) const CARGO_RUN: &str = concat!(
    "RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked,id=tako-cargo-registry-${TAKO_PACKAGE_CACHE} ",
    "--mount=type=cache,target=/usr/local/cargo/git,sharing=locked,id=tako-cargo-git-${TAKO_PACKAGE_CACHE}",
);

pub(super) fn compile(file: &mut super::Dockerfile, names: &[String], executable: &str) {
    // The first --bin is the HTTP entry and may have a different output
    // path. Remaining --bin pairs keep their names for hooks and workers.
    const BUILD: &str = r#"entry=$1
shift
mkdir /cargo-output
trap 'rm -rf -- /cargo-output' EXIT
cargo build --release --locked --target-dir /cargo-output "$@"
install -D -- "/cargo-output/release/$2" "/out/$entry"
shift 2
while [ "$#" -gt 0 ]; do
    install -D -- "/cargo-output/release/$2" "/out/$2"
    shift 2
done"#;
    let mut args = vec!["sh", "-ec", BUILD, "tako-cargo", executable];
    for name in names {
        args.extend(["--bin", name.as_str()]);
    }
    file.exec(CARGO_RUN, &args);
}
