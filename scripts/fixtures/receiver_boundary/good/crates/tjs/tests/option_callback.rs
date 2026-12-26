#[test]
fn a_callback_returned_from_eval_keeps_its_receiver_and_null_context() {
    let answer = run_with_members_options(engine, script, "option_callback", globals, options);
}
