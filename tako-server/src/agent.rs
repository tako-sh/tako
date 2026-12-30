fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("TAKO_SYSTEM_SERVICES").is_some() {
        // SAFETY: first action after exec, before tracing and Tokio start.
        unsafe { tako_socket::activation::init()? };
    }
    tako_server::agent_main()
}
