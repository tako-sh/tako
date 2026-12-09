fn main() {
    tako::schema::Application::new("users")
        .handlers(&users::handlers().unwrap())
        .print()
        .unwrap();
}
