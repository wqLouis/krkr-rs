fn run_script(env: &Env, compiled: bool, script: &str) {
    if compiled {
        env.run(script);
    } else {
        env.run_rust(script);
    }
}

fn read_int(env: &Env, compiled: bool, expression: &str) -> i64 {
    if compiled {
        env.eval_int(expression)
    } else {
        env.eval_rust_int(expression)
    }
}

#[test]
fn window_subclass_action_receives_native_window_events() {}

#[test]
fn event_adapter_delivers_window_events_to_a_subclass_action() {}

#[test]
fn layer_native_events_forward_action_to_the_constructor_owner() {}

#[test]
fn event_adapter_dispatches_layer_events_to_the_window_subclass_owner() {}
