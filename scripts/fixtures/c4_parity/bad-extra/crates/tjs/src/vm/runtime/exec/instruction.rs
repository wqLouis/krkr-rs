const STEP_FAMILY_BASE: i32 = 100;
const STEP_FAMILY_COUNT: i32 = 0;
const OP_FAMILY_BASE: i32 = 100;
const OP_FAMILY_COUNT: i32 = 0;

fn decode() {
    let op = match opcode {
        vm::CONST => Op::Const,
        vm::ADD => Op::Add,
        vm::INC => Op::Inc,
        vm::INC_PD => Op::IncPd,
        vm::INC_PI => Op::IncPi,
        vm::INC_P => Op::IncP,
        vm::ZORK => Op::Zork,
    };
}
