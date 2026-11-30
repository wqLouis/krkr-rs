const STEP_FAMILY_BASE: i32 = 100;
const STEP_FAMILY_COUNT: i32 = 0;
const OP_FAMILY_BASE: i32 = 100;
const OP_FAMILY_COUNT: i32 = 0;

fn layout_of(opcode: i32) {
    if matches!(opcode, vm::CONST | vm::ADD | vm::INC | vm::INC_PD | vm::INC_PI | vm::INC_P | vm::ZORK) {
        return;
    }
}
pub fn operator_of(opcode: i32) -> Option<i32> { None }
pub fn step_of(opcode: i32) -> Option<bool> { None }
fn form_of(offset: i32) -> i32 { offset }
