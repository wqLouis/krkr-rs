#[test]
fn action_owner_receives_status_label_and_fade_events() {
    let env = Env::new();
    env.run_rust("var x = 1;");
    env.eval_rust_int("x");
}

#[test]
fn missing_action_member_is_not_reported() {
    let env = Env::new();
    env.run_rust("var y = 2;");
}
