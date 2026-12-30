//! Isolated OCI entrypoint. The host proxy never runs this as a child.
fn main() -> Result<(), String> {
    let socket = std::env::args_os().nth(1).ok_or("Expected worker socket")?;
    if socket == "--stdio" {
        return tako_images::worker::serve(std::io::stdin().lock(), std::io::stdout().lock());
    }
    tako_server::serve_image_worker(std::path::Path::new(&socket))
}
