use super::is_standalone_timer_wait;

#[test]
fn rejects_standalone_js_timer_waits() {
    let rejected = [
        "await new Promise(resolve=>setTimeout(resolve,14000))",
        "await new Promise(resolve => setTimeout(resolve, 14000));",
        "  await   new Promise( ( resolve ) => setTimeout( resolve , 14000 ) ) ; \n",
        "await new Promise((r) => setTimeout(r, 5000))",
        "await new Promise((resolve, reject) => { setTimeout(resolve, 10_000); });",
        "await new Promise(function(resolve) { setTimeout(resolve, 1000); })",
        "await new Promise(function wait(done) { return setTimeout(done, 2500); });",
        "await new Promise(r => setTimeout(() => r(), 15 * 1000));",
        "await new Promise(r => setTimeout(() => { r(); }, 1e4));",
        "await new Promise(r => setTimeout(function() { r(); }, 1500.5));",
        "// wait for child report\nawait new Promise(resolve => setTimeout(resolve, 14000));",
        "/* pause */ return await new Promise(done => setTimeout(done, 5000));",
        "void await new Promise(r => setTimeout(r, 2000))",
        "new Promise(r => setTimeout(r, 2000));",
        "await new Promise(r => globalThis.setTimeout(r, 5000));",
        "setTimeout(() => {}, 5000);",
        "setTimeout(function() {}, 5000)",
        "globalThis.setTimeout(() => undefined, 5000);",
        "await new Promise(r => setTimeout(r, 1000)); await new Promise(r => setTimeout(r, 2000));",
    ];

    for source in rejected {
        assert!(
            is_standalone_timer_wait(source),
            "expected standalone timer wait to be rejected: {source:?}"
        );
    }
}

#[test]
fn preserves_real_code_mode_cells_and_mentions_of_set_timeout() {
    let allowed = [
        "",
        "   ",
        "// just a comment",
        "await new Promise(done => setTimeout(done, 1)); text(\"ack\");",
        "await new Promise((resolve) => setTimeout(resolve, 10));\ntext(\"timer done\");",
        "text(\"await new Promise(resolve => setTimeout(resolve, 14000))\");",
        "const start = Date.now();\nawait new Promise(r => setTimeout(r, 100));\ntext(String(Date.now() - start));",
        "for (let i = 0; i < 3; i++) { const r = await tools.lookup({key: 'a'}); if (r.ok) break; await new Promise(r => setTimeout(r, 100)); }",
        "const p = await tools.exec_command({cmd: 'echo hi'}); text(JSON.stringify(p));",
        "setTimeout(runNextStep, 1000);",
        "await new Promise(r => setTimeout(() => { text('hi'); r(); }, 100));",
        "await new Promise(resolve => setTimeout(otherCallback, 1000));",
        "await new Promise(r => setTimeout(r, computeDelay()));",
        "/* unterminated comment await new Promise(r => setTimeout(r, 1000))",
    ];

    for source in allowed {
        assert!(
            !is_standalone_timer_wait(source),
            "expected real Code Mode cell to be preserved: {source:?}"
        );
    }
}
