struct Closure;

impl Closure {
    pub fn bound(object: Rc<dyn Dispatch>) -> Self {
        if object.closure_unbound() {
            return Self::new(object);
        }
        match object.closure_receiver() {
            Some(receiver) => Self::with(Some(object), Some(receiver)),
            None => Self::of(Handles::Bound(object)),
        }
    }
}
