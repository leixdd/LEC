fn main() {
    if std::env::args().any(|a| a == "--mcp") {
        return local_email_client::mcp::serve();
    }
    local_email_client::app().run();
}
