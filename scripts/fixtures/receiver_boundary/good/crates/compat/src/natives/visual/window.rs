fn dispatch_action_event(
    host: &'static Tjs2Engine,
    defer: &dyn Dispatch,
    event: ActionEvent<'_>,
    arguments: &[Variant],
    members: &[EventMember],
) -> Result<(), ObjectError> {
    let ActionEvent {
        owner,
        target,
        what,
        event_type,
    } = event;
    let target_copy = host
        .duplicate_retained(target.raw_id())
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let target_id = target_copy.raw_id();
    host.set_member(dictionary.raw_id(), "target", &TjsValue::Retained(target_id))?;
    let event_copy = host.duplicate_retained(dictionary.raw_id())?;
    let owner_copy = host.duplicate_retained(owner.raw_id())?;
    drop(dictionary);
    defer.defer(Box::new(move || {
        host.call_member(owner_copy.raw_id(), "action", &[TjsValue::Retained(event_copy.raw_id())])?;
        Ok(Variant::Void)
    }))?;
    Ok(())
}

fn action_target(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    payload: &WindowInst,
    objthis: Option<&dyn Dispatch>,
) -> Result<DetachedValue, ObjectError> {
    if let Some(object) = objthis {
        return retain_receiver(host, globals, object, "Window");
    }
    let object = owning_dispatch(payload)?;
    retain_host_object(host, &object, globals)
        .map_err(|error| engine_error(format!("Window: {error}")))
}
