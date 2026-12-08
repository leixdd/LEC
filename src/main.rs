fn main() {
    if std::env::args().any(|a| a == "--mcp") {
        return local_email_client::mcp::serve();
    }
    // Linux: the Wayland app_id / X11 WM_CLASS, matching local-email-client.desktop.
    #[cfg(target_os = "linux")]
    rune::set_app_id("local-email-client");
    local_email_client::app().run();
}
