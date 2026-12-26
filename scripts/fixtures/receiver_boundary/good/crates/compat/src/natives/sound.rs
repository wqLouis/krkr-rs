fn forward_action(
    engine: *mut c_void,
    payload: &SoundInst,
    arguments: &[Variant],
    spec: ActionSpec,
) -> Result<Variant, ObjectError> {
    owning_dispatch(payload)?.defer(Box::new(move || {
        let event_id = event_handle.raw_id();
        if let Err(error) =
            host.call_member(owner.raw_id(), "action", &[TjsValue::Retained(event_id)])
            && !is_missing_member(&error)
        {
            log::warn!("compat.sound: {} action dispatch failed: {error}", spec.what);
        }
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

fn is_missing_member(error: &str) -> bool {
    (error.starts_with("Member \"") && error.ends_with("\" does not exist"))
        || error == "the member must exist"
        || error == "the member does not exist"
}
