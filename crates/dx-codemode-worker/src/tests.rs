use std::time::Duration;

use super::evaluate_for_test;
use dx_codemode_protocol::{Budget, EncodedText, FromWorker, Payload, Request, ToWorker, VERSION};

#[test]
fn promises_submit_in_order_and_correlate_out_of_order_replies() {
    let mut input = Vec::new();
    let mut budget = Budget::default();
    let code = r#"
        const invalid = await tools.call('read_file', {nested: undefined}).then(() => false, () => true);
        const result = await Promise.all([tools.call('read_file', {path: 'left'}), tools.schema('read_file')]);
        return [invalid, Object.isFrozen(tools), ...result];
    "#;
    budget
        .write(
            &mut input,
            &ToWorker::Start {
                version: VERSION,
                code: code.to_owned(),
                timeout_ms: 60_000,
            },
        )
        .unwrap();
    for (id, value) in [(2, "schema"), (1, "file")] {
        budget
            .write(
                &mut input,
                &ToWorker::Reply {
                    id,
                    response: Ok(Payload::Json {
                        value: value.into(),
                    }),
                },
            )
            .unwrap();
    }
    let mut output = Vec::new();
    super::worker(&input[..], &mut output).unwrap();
    let mut output = &output[..];
    assert!(matches!(
        budget.read(&mut output).unwrap(),
        FromWorker::Ready { version: VERSION }
    ));
    assert!(
        matches!(budget.read(&mut output).unwrap(), FromWorker::Request { id: 1, request: Request::Call { name, args } } if name == "read_file" && args == serde_json::json!({"path":"left"}))
    );
    assert!(
        matches!(budget.read(&mut output).unwrap(), FromWorker::Request { id: 2, request: Request::Schema { name } } if name == "read_file")
    );
    let FromWorker::Finished { result } = budget.read(&mut output).unwrap() else {
        panic!("expected a result")
    };
    assert_eq!(result.unwrap().0, r#"[true,true,"file","schema"]"#);
    assert!(output.is_empty());
}

#[test]
fn async_scripts_return_only_supported_explicit_values() {
    for (script, expected) in [
        (
            "return await Promise.resolve({a: [1, true, null]})",
            r#"{"a":[1,true,null]}"#,
        ),
        ("await 1;", ""),
        ("return 'α\tβ'", "α\tβ"),
        (
            "return [typeof console, typeof process, typeof setTimeout]",
            r#"["undefined","undefined","undefined"]"#,
        ),
    ] {
        assert_eq!(
            evaluate_for_test(script, Duration::from_secs(2)).unwrap(),
            expected
        );
    }

    for script in [
        "return {a: undefined}",
        "return [NaN]",
        "return 1n",
        "const a = {}; a.a = a; return a",
        "return [ , 1]",
        r"return ['\ud800']",
        "return 'α'.repeat(16385)",
    ] {
        assert!(
            evaluate_for_test(script, Duration::from_secs(2)).is_err(),
            "{script}"
        );
    }
}

#[test]
fn result_encoding_rejects_bridge_work_submitted_during_conversion() {
    let mut budget = Budget::default();
    let code = "return new Proxy({}, {ownKeys() { tools.search('file'); return []; }});";
    let mut input = Vec::new();
    budget
        .write(
            &mut input,
            &ToWorker::Start {
                version: VERSION,
                code: code.to_owned(),
                timeout_ms: 60_000,
            },
        )
        .unwrap();
    let mut output = Vec::new();
    super::worker(&input[..], &mut output).unwrap();
    let mut output = &output[..];
    let _: FromWorker = budget.read(&mut output).unwrap();
    assert!(matches!(
        budget.read(&mut output).unwrap(),
        FromWorker::Finished { result: Err(_) }
    ));
    assert!(output.is_empty(), "conversion must not submit requests");
}

#[test]
fn the_host_budget_bounds_the_script() {
    let mut budget = Budget::default();
    let mut input = Vec::new();
    budget
        .write(
            &mut input,
            &ToWorker::Start {
                version: VERSION,
                code: "while (true) {}".to_owned(),
                timeout_ms: 50,
            },
        )
        .unwrap();
    let mut output = Vec::new();
    super::worker(&input[..], &mut output).unwrap();
    let mut output = &output[..];
    let _: FromWorker = budget.read(&mut output).unwrap();
    assert!(
        matches!(
            budget.read(&mut output).unwrap(),
            FromWorker::Finished { result: Err(_) }
        ),
        "the script budget comes from the host"
    );
}

#[test]
fn nested_replies_carry_structured_metadata_to_the_script() {
    let mut budget = Budget::default();
    let code = r#"
        const started = await tools.call('bash', {command: 'long-job'});
        const plain = await tools.call('read_file', {path: 'notes.txt'});
        return [started.metadata.process_id, started.metadata.background, plain.metadata];
    "#;
    let mut input = Vec::new();
    budget
        .write(
            &mut input,
            &ToWorker::Start {
                version: VERSION,
                code: code.to_owned(),
                timeout_ms: 60_000,
            },
        )
        .unwrap();
    for (id, metadata, content) in [
        (
            1,
            Some(serde_json::json!({"process_id": "proc-1", "background": true})),
            "started proc-1 in the background",
        ),
        (2, None, "notes"),
    ] {
        budget
            .write(
                &mut input,
                &ToWorker::Reply {
                    id,
                    response: Ok(Payload::Tool {
                        status: "ok".to_owned(),
                        content: EncodedText(content.to_owned()),
                        truncated: false,
                        mime_types: Vec::new(),
                        metadata,
                    }),
                },
            )
            .unwrap();
    }
    let mut output = Vec::new();
    super::worker(&input[..], &mut output).unwrap();
    let mut output = &output[..];
    for _ in 0..3 {
        let _: FromWorker = budget.read(&mut output).unwrap();
    }
    let FromWorker::Finished { result } = budget.read(&mut output).unwrap() else {
        panic!("expected a script result")
    };
    assert_eq!(result.unwrap().0, r#"["proc-1",true,null]"#);
    assert!(output.is_empty());
}

#[test]
fn runaway_stack_and_heap_fail_without_hanging() {
    let heap_test = |mib| {
        evaluate_for_test(
            &format!("return new ArrayBuffer({mib} * 1024 * 1024).byteLength"),
            Duration::from_secs(2),
        )
    };
    assert_eq!(heap_test(8).unwrap(), "8388608");
    assert!(heap_test(70).is_err());
    for script in [
        "while (true) {}",
        "function recurse() { return recurse() } return recurse()",
        "const a = []; while (true) a.push(new Array(100_000).fill(a))",
    ] {
        assert!(
            evaluate_for_test(script, Duration::from_millis(100)).is_err(),
            "{script}"
        );
    }
}
