impl EngineCore {
    fn member_read_with_flags_in(
        &self,
        machine: &Machine,
        id: RetainedId,
        name: &TjsString,
        flags: u32,
    ) -> Result<Option<Variant>, CoreError> {
        let (object, objthis) = self.object(id)?;
        let receiver = Some(objthis.unwrap_or_else(|| Rc::clone(&object)));
        match machine.member_get(
            object.as_ref(),
            name,
            MemberFlags::from_bits(flags),
            receiver.as_ref(),
            None,
        ) {
            Ok(answer) => {
                // A native callable read from an object carries the object that
                // holds it as its receiver, the receiver a native class member
                // copied onto its instance keeps. A script callable read from a
                // classless host object is that object's mirrored method and
                // carries it too. Any other script value keeps the receiver it
                // was stored with, including none.
                let value = match answer.value {
                    Variant::Object(closure)
                        if closure.objthis().is_none()
                            && closure.object().is_some_and(|held| {
                                held.binds_member_receiver()
                                    || (object.class_names().is_empty()
                                        && held.context().is_some_and(|context| {
                                            context.kind() != ContextType::Property
                                        }))
                            }) =>
                    {
                        let reached = answer.objthis.unwrap_or_else(|| Rc::clone(&object));
                        Variant::Object(closure.rebind(Some(reached)))
                    }
                    other => other,
                };
                Ok(Some(value))
            }
            _ => Ok(None),
        }
    }
}
