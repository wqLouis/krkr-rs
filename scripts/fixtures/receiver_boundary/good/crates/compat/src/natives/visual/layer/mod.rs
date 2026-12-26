struct LayerInst {
    action_owner: Option<DetachedValue>,
}

fn construct_layer(
    engine: *mut c_void,
    arguments: &[Variant],
    inst: &mut LayerInst,
) -> Result<(), ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let host = resolved.engine();
    let action_owner = match arguments.first() {
        Some(Variant::Object(closure)) if !closure.is_null() => Some(
            host.retain_closure(closure)
                .map_err(|error| engine_error(format!("Layer: {error}")))?,
        ),
        _ => None,
    };
    inst.action_owner = action_owner;
    Ok(())
}

fn layer_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("setPos", rust_member(engine, layer_set_pos)),
        ("onClick", event_member(engine, events::on_click)),
        ("onHitTest", rust_member(engine, events::on_hit_test)),
        ("onMouseDown", event_member(engine, events::on_mouse_down)),
    ];
}
