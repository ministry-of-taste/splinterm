use std::{path::Path, time::Duration};

use serde_json::{Value, json};
use splinterm_mcp::code::execute;
use tokio_util::sync::CancellationToken;

const BIN: &str = env!("CARGO_BIN_EXE_splinterm-mcp");

async fn run(source: &str) -> Value {
    execute(Path::new(BIN), source, 3000, &CancellationToken::new()).await
}

#[tokio::test]
async fn an_inheritable_host_descriptor_stays_in_the_parent() {
    use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};

    // A host can pass open files to the adapter along with its stdio pipes.
    let file = std::fs::File::open("/dev/null").unwrap();
    fcntl_setfd(&file, FdFlags::empty()).unwrap();
    let report = run("return 42").await;
    assert_eq!(report["result"], 42, "{report}");
    assert_eq!(fcntl_getfd(&file).unwrap(), FdFlags::empty());
}

#[tokio::test]
async fn a_fresh_worker_has_only_the_explicit_host_api() {
    let report = run(r#"
        sp.log("ready", 42)
        await sp.sleep(1)
        globalThis.leftover = 7
        let loaded = false
        try { await import("std"); loaded = true } catch {}
        return [typeof require, typeof fetch, typeof process, typeof std, typeof os, loaded]
    "#)
    .await;
    assert_eq!(
        report["result"],
        json!([
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            "undefined",
            false
        ]),
        "{report}"
    );
    assert_eq!(report["logs"], json!(["ready 42"]));
    assert_eq!(
        report["calls"],
        json!([{"op":"log","ok":true},{"op":"sleep","ok":true}])
    );
    assert_eq!(run("return typeof leftover").await["result"], "undefined");
}

#[tokio::test]
async fn worker_errors_do_not_include_the_source_or_thrown_values() {
    for source in [
        "const secret: number = 1",
        "throw Error('secret')",
        "return 10n",
        "await new Promise(() => {})",
    ] {
        let report = run(source).await;
        assert_eq!(report["ok"], false, "{report}");
        assert!(!report.to_string().contains("secret"));
    }
    assert!(
        run("const x: number = 1").await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TypeScript")
    );
    let caught =
        run("try {await sp.sleep(-2)} catch(e) {return [e instanceof SplintermError,e.code]}")
            .await;
    assert_eq!(caught["result"], json!([true, "invalid_argument"]));
    assert_eq!(
        run("await sp.sleep(-1)").await["error"]["code"],
        "invalid_argument"
    );
}

#[tokio::test]
async fn bounds_apply_even_when_caught_or_the_worker_dies() {
    let calls = run("for(let i=0;i<1000;i++) try{sp.log(i)}catch{}").await;
    assert_eq!(calls["calls"].as_array().unwrap().len(), 64);
    assert_eq!(calls["error"]["code"], "resource_limit");
    let logs = run("sp.log('🌏'.repeat(8000)); sp.log('lost')").await;
    assert_eq!(logs["logs"][0].as_str().unwrap().len(), 16 * 1024);
    assert_eq!(logs["truncated"], true);
    let result = run("return 's'.repeat(300000)").await;
    assert_eq!(result["truncated"], true);
    assert_eq!(result["result"], Value::Null);
    let memory = run("const a=[]; for(;;) a.push(new Uint8Array(1024*1024))").await;
    assert_eq!(memory["ok"], false, "{memory}");
    assert_eq!(run("return 42").await["result"], 42);
}

#[tokio::test]
async fn deadlines_and_cancellation_leave_the_adapter_usable() {
    for code in [
        "sp.log('first'); while(true){}",
        "sp.log('first'); await sp.sleep(5000)",
    ] {
        let partial = execute(Path::new(BIN), code, 250, &CancellationToken::new()).await;
        assert_eq!(partial["timed_out"], true, "{partial}");
        assert_eq!(partial["logs"], json!(["first"]));
    }
    let token = CancellationToken::new();
    let (outcome, ()) = tokio::join!(
        execute(Path::new(BIN), "while(true){}", 5000, &token),
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        }
    );
    assert_eq!(outcome["error"]["code"], "cancelled");
    assert_eq!(run("return 'alive'").await["result"], "alive");
}

#[tokio::test]
async fn destructive_actions_and_ambiguous_takeover_are_rejected_locally() {
    let report = run(r#"
        const s = {id:"018f4d8c-2a18-4b31-8c2f-9e7c5de77103", incarnation:1}
        const out = []
        for (const action of [
          () => sp.kill(s), () => sp.close(s,{confirm:1}),
          () => sp.closeDojo(s.id,{confirm:"true"}), () => sp.closeFloatingSplint(s,{confirm:false}),
          () => sp.revoke("1",{confirm:false}),
          () => sp.withControl(s, async () => {}, {transfer:true,takeover:true}),
          () => sp.withControl(s, async () => {}, {takeover:1}),
          () => sp.screen({...s,incarnation:2**53}),
          () => sp.search(s,"err",{mode:"glob"}),
          () => sp.setFloatingSplintRect(s,{x:500,y:100,width:501,height:200}),
          () => sp.swapSplints(s,s),
          () => sp.jumpPrompt(s,"up")
        ]) {
          try { await action() } catch(e) { out.push(e.code) }
        }
        return out
    "#)
    .await;
    assert_eq!(
        report["result"],
        json!([
            "confirmation_required",
            "confirmation_required",
            "confirmation_required",
            "confirmation_required",
            "confirmation_required",
            "invalid_argument",
            "invalid_argument",
            "invalid_argument",
            "invalid_argument",
            "invalid_argument",
            "invalid_argument",
            "invalid_argument"
        ]),
        "{report}"
    );
}

#[tokio::test]
async fn code_status_never_treats_an_explicit_bad_target_as_the_enclosing_pane() {
    let report = run(r#"
        const errors = []
        for (const splint of [{}, null, undefined, "pane", {incarnation:2},
            {id:"018f4d8c-2a18-4b31-8c2f-9e7c5de77103"}]) {
          try { await sp.status("working", {splint}) }
          catch(e) { errors.push(e.message) }
        }
        return errors
    "#)
    .await;
    assert_eq!(
        report["result"],
        json!(vec!["invalid Code Mode arguments"; 6]),
        "{report}"
    );
}
