use std::time::Duration;

use super::evaluate_for_test;
use crate::protocol::{Budget, FromWorker, Payload, Request, ToWorker, VERSION};

#[test]
fn frames_reject_bad_length_utf8_and_unknown_fields() {
    let mut budget = Budget::default();
    for input in [
        0_u32.to_be_bytes().to_vec(),
        (128_u32 * 1024 + 1).to_be_bytes().to_vec(),
        b"\x00\x00\x00\x01\xff".to_vec(),
        b"\x00\x00\x00\x02{".to_vec(),
    ] {
        assert!(budget.read::<ToWorker>(&input[..]).is_err());
    }

    let body = br#"{"type":"start","version":1,"code":"YQ==","extra":true}"#;
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(body);
    assert!(budget.read::<ToWorker>(&frame[..]).is_err());
}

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
