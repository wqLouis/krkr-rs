pub trait Dispatch {
    fn prop_get(&self) -> u32;
    fn prop_set(&self) -> u32;
    fn func_call(&self) -> u32;
}
