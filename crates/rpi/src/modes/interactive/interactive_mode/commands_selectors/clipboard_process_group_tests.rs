use super::*;

/// #11179: the paste/read clipboard path is detached too.
#[test]
fn clipboard_read_commands_lead_their_own_process_group() {
    let out = run_clipboard_command(
        "sh",
        &[
            "-c",
            "read -r _ _ _ _ pgrp _ < /proc/self/stat; echo \"$$ $pgrp\"",
        ],
        Duration::from_secs(5),
    )
    .expect("query command succeeds");
    let text = String::from_utf8(out).expect("utf8 output");
    let mut fields = text.split_whitespace();
    let pid: i32 = fields.next().expect("pid").parse().expect("pid int");
    let pgrp: i32 = fields.next().expect("pgrp").parse().expect("pgrp int");
    assert_eq!(
        pid, pgrp,
        "clipboard reader must lead its own process group"
    );
}
