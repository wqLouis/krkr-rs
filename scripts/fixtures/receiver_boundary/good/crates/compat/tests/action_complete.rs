mod common;

use common::{Env, link_plugin, vm_lock};

#[test]
fn a_cloned_action_complete_runs_on_its_target() {
    let _lock = vm_lock();
    let env = Env::new();
    link_plugin(env.engine(), "ScriptsEx.dll");
    env.run(SCRIPT);
}
