struct CHandle {
    receiver: Option<Rc<dyn Dispatch>>,
    closure_unbound: bool,
}

impl Dispatch for CHandle {
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        let handle = Self {
            receiver: self.receiver.clone(),
            closure_unbound: self.closure_unbound,
        };
        Some(Rc::new(handle))
    }

    fn closure_receiver(&self) -> Option<Rc<dyn Dispatch>> {
        self.receiver.clone()
    }

    fn closure_unbound(&self) -> bool {
        self.closure_unbound
    }
}
