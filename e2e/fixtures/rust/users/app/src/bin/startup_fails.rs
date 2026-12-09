#[tako::axum::main]
async fn main() -> Result<axum::Router, std::io::Error> {
    Err(std::io::Error::other("fixture startup failed"))
}
