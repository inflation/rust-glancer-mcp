pub fn glancer_smoke() -> u32 { 42 }
pub fn call() -> u32 { glancer_smoke() }
pub trait Marker {}
pub struct Target;
impl Marker for Target {}
pub fn call_dependency() -> u32 { glancer_dependency::dependency_marker() }
