fn dispatch_event(
    engine: *mut c_void,
    inst: &mut LayerInst,
    objthis: Option<&dyn Dispatch>,
    event_type: &str,
    required_args: usize,
    members: &[EventMember],
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(owner) = inst.action_owner.as_ref() else {
        return Ok(Variant::Void);
    };
    let receiver = objthis.ok_or_else(|| engine_error("missing"))?;
    let target = retain_receiver(host, &globals, receiver, "Layer")?;
    dispatch_action_event(
        host,
        receiver,
        ActionEvent {
            owner,
            target: &target,
            what: &what,
            event_type,
        },
        arguments,
        members,
    )?;
    Ok(Variant::Void)
}
