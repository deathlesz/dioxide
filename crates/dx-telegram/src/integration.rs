use super::*;
use dx_core::question::{
    Question, QuestionOption, QuestionOutcome, QuestionRequest, QuestionRouter,
};
use dx_openai::test_support::{FakeServer, Reply, sse_frame};
use dx_session::{
    config::{self, ConfigPaths, EnvSource, ProjectConfigSnapshot},
    root,
    runtime::{OpenTarget, Services},
    state::StatePaths,
    trust::ProjectTrust,
};
use serde_json::{Value, json};

fn user(id: u64) -> Value {
    json!({"id":id,"first_name":"test","is_bot":id==99})
}

fn message(sender: u64, chat: i64, text: &str) -> Value {
    json!({"message_id":10,"date":1700000000,"from":user(sender),"chat":{"type":"private","id":chat},"text":text})
}

fn incoming(value: Value) -> UpdateKind {
    serde_json::from_str::<Update>(&json!({"update_id":1,"message":value}).to_string())
        .unwrap()
        .kind
}

fn callback(sender: u64, id: i32, index: &str) -> UpdateKind {
    let mut m = message(99, 7, "question");
    m["message_id"] = json!(id);
    serde_json::from_str::<Update>(&json!({"update_id":2,"callback_query":{"id":"a","from":user(sender),"chat_instance":"b","message":m,"data":index}}).to_string()).unwrap().kind
}

fn success(value: Value) -> Reply {
    Reply::json(json!({"ok":true,"result":value}).to_string())
}

fn chat(server: &FakeServer) -> bot::Chat {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    bot::Chat {
        bot: Bot::with_client(
            "99:test",
            teloxide_core::net::default_reqwest_settings()
                .no_proxy()
                .build()
                .unwrap(),
        )
        .set_api_url(server.base_url().parse().unwrap()),
        id: ChatId(7),
    }
}

#[test]
fn rejects_impersonation_forwarding_groups_and_cross_chat_callbacks() {
    let users = HashSet::from([7, 8]);
    let check = |u| authorized(&u, UserId(99), &users);
    assert_eq!(check(incoming(message(7, 7, "hello"))), Some(ChatId(7)));
    assert_eq!(check(callback(7, 10, "0")), Some(ChatId(7)));
    assert_eq!(check(callback(8, 10, "0")), None);
    for (from, to) in [(7, 8), (8, 7), (1, 1), (99, 99)] {
        assert_eq!(check(incoming(message(from, to, "hello"))), None);
    }
    let mut m = message(7, 7, "hello");
    m["chat"] = json!({"id":-5,"type":"group","title":"group"});
    assert_eq!(check(incoming(m)), None);
    let mut m = message(7, 7, "/code");
    m["forward_origin"] = json!({"type":"user","sender_user":user(2),"date":1700000000});
    assert_eq!(check(incoming(m)), None);
}

#[tokio::test]
async fn poll_discards_backlog_and_never_opens_for_untrusted_updates() {
    let server=FakeServer::start(vec![
        success(json!({"id":99,"is_bot":true,"first_name":"dx","username":"dx_bot","can_join_groups":false,"can_read_all_group_messages":false,"supports_inline_queries":false,"has_main_web_app":false})),
        success(json!(true)),
        success(json!([{"update_id":9,"message":message(7,7,"old")} ])),
        Reply::status(502,r#"{"ok":false,"error_code":502,"description":"Bad Gateway"}"#),
        success(json!([{"update_id":9,"message":message(7,7,"duplicate")},{"update_id":10,"message":message(6,6,"unauthorized")} ])),
        Reply::status(409,r#"{"ok":false,"error_code":409,"description":"Conflict"}"#)
    ]).await;
    let result = timeout(
        // teloxide waits ten seconds on HTTP 5xx before returning the API error.
        Duration::from_secs(20),
        poll(
            chat(&server).bot,
            HashSet::from([7]),
            || panic!("unauthorized session"),
            &mut JoinSet::new(),
            watch::channel(false).1,
        ),
    )
    .await
    .unwrap();
    assert!(result.contains("refused"));
    let requests = server.requests();
    assert!(
        requests[1].path.ends_with("/SetMyCommands"),
        "{:?}",
        requests.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    assert_eq!(requests[1].body["scope"]["type"], "all_private_chats");
    let names: Vec<_> = requests[1].body["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["command"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"cancel") && names.contains(&"swarm") && names.len() == 19);
    assert_eq!(requests[2].body["offset"], -1);
    assert_eq!(requests[3].body["offset"], 10);
    assert_eq!(requests[4].body["offset"], 10);
    assert_eq!(requests[5].body["offset"], 11);
}

#[tokio::test]
async fn question_rejects_stale_then_combines_buttons_and_direct_text() {
    let server = FakeServer::start(vec![success(message(99, 7, "question")); 4]).await;
    let chat = chat(&server);
    let (tx, mut rx) = mpsc::channel(1);
    let router = question::Router(tx);
    let request = QuestionRequest {
        questions: vec![Question {
            header: "Pick".into(),
            question: "Which?".into(),
            options: ["A", "B"]
                .map(|s| QuestionOption {
                    label: s.into(),
                    description: "option".into(),
                    preview: None,
                })
                .into(),
            multi_select: true,
        }],
    };
    let answer = tokio::spawn(async move { router.ask(request).await });
    let pending = question::Pending::show(&chat, rx.recv().await.unwrap())
        .await
        .unwrap();
    let pending = pending.answer(&chat, &callback(7, 9, "0")).await.unwrap();
    let pending = pending.answer(&chat, &callback(7, 10, "1")).await.unwrap();
    let mut reply = message(7, 7, "and more");
    reply["reply_to_message"] = message(99, 7, "question");
    assert!(pending.answer(&chat, &incoming(reply)).await.is_none());
    let QuestionOutcome::Answered(answers) = answer.await.unwrap() else {
        panic!("no answer")
    };
    assert_eq!(answers[0].selected, [1]);
    assert_eq!(answers[0].custom.as_deref(), Some("and more"));
}

fn options(dir: &std::path::Path, provider: &FakeServer) -> OpenOptions {
    let env = EnvSource::Map(
        [
            ("LITELLM_API_KEY".into(), "test".into()),
            ("LITELLM_BASE_URL".into(), provider.base_url()),
            (
                "XDG_STATE_HOME".into(),
                dir.join("state").display().to_string(),
            ),
            ("HOME".into(), dir.display().to_string()),
        ]
        .into(),
    );
    let paths = ConfigPaths {
        system: vec![],
        system_dirs: vec![],
        user: dir.join("user.toml"),
        project: dir.join("project.toml"),
        explicit: None,
    };
    let mut settings = config::resolve(
        root::discover(dir).unwrap(),
        dir.into(),
        &paths,
        &Default::default(),
        &env,
        false,
        (
            &ProjectConfigSnapshot::load(&paths.project).unwrap(),
            ProjectTrust::Restricted,
        ),
    )
    .unwrap();
    settings.model = Some("litellm:vendor/model-a".into());
    OpenOptions {
        settings,
        paths: StatePaths::discover(&env).unwrap(),
        target: OpenTarget::New { lazy: true },
        explicit_model: true,
        explicit_mode: true,
        remember_model: false,
        capabilities: Default::default(),
        services: Services {
            auth_sources: Default::default(),
            catalog: None,
            instructions: Default::default(),
        },
    }
}

fn completion(text: &str) -> Reply {
    let body = [
        json!({"index":0,"delta":{"content":text}}),
        json!({"index":0,"delta":{},"finish_reason":"stop"}),
    ]
    .map(|choice| sse_frame(&json!({"id":"gen-1","choices":[choice]}).to_string()));
    Reply::sse(vec![
        format!("{}{}", body.concat(), sse_frame("[DONE]")).into_bytes(),
    ])
}

#[tokio::test]
async fn cancellation_bypasses_a_full_input_queue() {
    let (tx, mut rx) = Mailbox::new();
    let mut stale = message(7, 7, "/cancel");
    stale["reply_to_message"] = message(99, 7, "old");
    tx.admit(incoming(stale));
    assert!(!rx.cancel.has_changed().unwrap());
    for _ in 0..40 {
        tx.admit(incoming(message(7, 7, "work")));
    }
    tx.admit(incoming(message(7, 7, "/cancel")));
    assert!(rx.cancel.has_changed().unwrap());
    assert_ne!(rx.input.recv().await.unwrap().0, *rx.cancel.borrow());
}

#[tokio::test]
async fn stale_command_reply_cannot_leave_plan_mode() {
    let dir = tempfile::tempdir().unwrap();
    let provider = FakeServer::start(vec![Reply::json(
        r#"{"data":[{"model_group":"vendor/model-a"}]}"#,
    )])
    .await;
    let server = FakeServer::start(vec![success(message(99, 7, "ok")); 8]).await;
    let (stop, shutdown) = watch::channel(false);
    let (tx, rx) = Mailbox::new();
    let mut opts = options(dir.path(), &provider);
    opts.settings.mode = dx_core::Mode::Plan;
    let task = tokio::spawn(session::serve(chat(&server), opts, rx, shutdown));
    let mut stale = message(7, 7, "/code");
    stale["reply_to_message"] = message(99, 7, "old");
    tx.admit(incoming(stale));
    for cmd in [
        "/status",
        "/coding",
        "/mode",
        "/tasks",
        "/agents",
        "/process",
        "/swarm status",
    ] {
        tx.admit(incoming(message(7, 7, cmd)));
    }
    timeout(Duration::from_secs(10), server.wait_for_requests(8))
        .await
        .unwrap();
    let requests = server.requests();
    let response = |i: usize| requests[i].body["text"].as_str().unwrap();
    assert!(response(0).contains("No matching question"));
    assert!(response(1).contains("Mode: Plan"));
    assert!(response(1).contains("Model: vendor/model-a"));
    assert!(response(1).contains("Activity:"));
    assert!(response(2).contains("Unknown command"));
    assert!(response(3).contains("Unknown command"));
    assert!(response(7).contains("No swarm"));
    stop.send_replace(true);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn private_chat_runs_prompt_and_shuts_down() {
    let dir = tempfile::tempdir().unwrap();
    let provider = FakeServer::start(vec![
        Reply::json(r#"{"data":[{"model_group":"vendor/model-a"}]}"#),
        completion("**final answer**"),
    ])
    .await;
    let server = FakeServer::start(vec![success(message(99, 7, "result")); 6]).await;
    let (stop, shutdown) = watch::channel(false);
    let (tx, rx) = Mailbox::new();
    let task = tokio::spawn(session::serve(
        chat(&server),
        options(dir.path(), &provider),
        rx,
        shutdown,
    ));
    tx.admit(incoming(message(7, 7, "hello")));
    timeout(Duration::from_secs(10), async {
        for n in 1..=6 {
            server.wait_for_requests(n).await;
            let request = &server.requests()[n - 1];
            if let Some(text) = request.body["text"].as_str() {
                assert_eq!(text.trim(), "final answer");
                assert_eq!(request.body["entities"][0]["type"], "bold");
                assert_eq!(request.body["chat_id"], 7);
                return;
            }
        }
        panic!("no final response");
    })
    .await
    .unwrap();
    stop.send_replace(true);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn reasoning_menu_buttons_apply_choice_and_reject_stale_click() {
    let dir = tempfile::tempdir().unwrap();
    let provider = FakeServer::start(vec![Reply::json(
        r#"{"data":[{"model_group":"vendor/model-a","supported_reasoning_efforts":["low","medium","high"]}]}"#,
    )])
    .await;
    let server = FakeServer::start(vec![
        success(message(99, 7, "menu")),
        success(json!(true)),
        success(message(99, 7, "edited")),
        success(message(99, 7, "edited")),
        success(json!(true)),
        success(message(99, 7, "stale")),
        success(message(99, 7, "extra")),
    ])
    .await;
    let (stop, shutdown) = watch::channel(false);
    let (tx, rx) = Mailbox::new();
    let task = tokio::spawn(session::serve(
        chat(&server),
        options(dir.path(), &provider),
        rx,
        shutdown,
    ));
    tx.admit(incoming(message(7, 7, "/reasoning")));
    timeout(Duration::from_secs(10), server.wait_for_requests(1))
        .await
        .unwrap();
    let menu = &server.requests()[0].body;
    assert!(menu["text"].as_str().unwrap().contains("Reasoning"));
    let buttons = menu["reply_markup"]["inline_keyboard"].as_array().unwrap();
    assert!(buttons.len() >= 3);
    let high = buttons
        .iter()
        .find_map(|row| {
            let button = &row[0];
            button["text"]
                .as_str()
                .unwrap()
                .contains("High")
                .then(|| button["callback_data"].as_str().unwrap().to_owned())
        })
        .expect("high reasoning button");
    tx.admit(callback(7, 10, &high));
    timeout(Duration::from_secs(10), server.wait_for_requests(4))
        .await
        .unwrap();
    let requests = server.requests();
    assert!(requests[2].path.ends_with("/EditMessageText"));
    assert!(
        requests[2].body["text"]
            .as_str()
            .unwrap()
            .contains("Reasoning set to High")
    );
    assert!(requests[3].path.ends_with("/EditMessageReplyMarkup"));
    tx.admit(callback(7, 10, &high));
    timeout(Duration::from_secs(10), server.wait_for_requests(6))
        .await
        .unwrap();
    assert!(
        server.requests()[5].body["text"]
            .as_str()
            .unwrap()
            .contains("outdated")
    );
    stop.send_replace(true);
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn first_turn_photo_with_or_without_caption_reaches_the_provider() {
    for caption in [None, Some("/code")] {
        let dir = tempfile::tempdir().unwrap();
        let provider = FakeServer::start(vec![
            Reply::json(r#"{"data":[{"model_group":"vendor/model-a","supports_vision":true}]}"#),
            completion("image received"),
        ])
        .await;
        let mut bytes = Reply::json("");
        bytes.content_type = "image/png".into();
        bytes.chunks = vec![
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x04\0\0\0\x04\x08\x06\0\0\0\0\0\0\0IEND".to_vec(),
        ];
        let server = FakeServer::start(vec![
            success(json!({"file_id":"large","file_unique_id":"b","file_path":"images/p.png"})),
            bytes,
            success(message(99, 7, "ok")),
            success(message(99, 7, "ok")),
        ])
        .await;
        let (stop, shutdown) = watch::channel(false);
        let (tx, rx) = Mailbox::new();
        let task = tokio::spawn(session::serve(
            chat(&server),
            options(dir.path(), &provider),
            rx,
            shutdown,
        ));
        tx.admit(photo_with_caption(caption));
        timeout(Duration::from_secs(8), provider.wait_for_requests(2))
            .await
            .unwrap();
        let requests = provider.requests();
        let content = requests[1].body["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .to_string();
        assert!(content.contains("data:image/png;base64,"));
        assert!(content.contains(caption.unwrap_or("Describe this image.")));
        stop.send_replace(true);
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn unknown_size_photo_is_bounded_by_downloaded_bytes() {
    let server = FakeServer::start(vec![
        success(json!({"file_id":"large","file_unique_id":"b","file_path":"images/p.jpg"})),
        Reply::json("1234567"),
    ])
    .await;
    let UpdateKind::Message(m) = photo() else {
        panic!("missing photo")
    };
    let result = chat(&server).image(&m, 8).await.unwrap_err();
    assert!(result.contains("size limit"));
    let requests = server.requests();
    assert_eq!(requests[0].body["file_id"], "large");
    // teloxide encodes the file path as one URL segment.
    assert!(requests[1].path.ends_with("/images%2Fp.jpg"));
}

fn photo() -> UpdateKind {
    photo_with_caption(None)
}

fn photo_with_caption(caption: Option<&str>) -> UpdateKind {
    let mut m = message(7, 7, "");
    m["caption"] = json!(caption);
    m.as_object_mut().unwrap().remove("text");
    m["photo"] = json!([
        {"file_id":"small","file_unique_id":"a","width":1,"height":1},
        {"file_id":"large","file_unique_id":"b","width":2,"height":2}
    ]);
    incoming(m)
}

#[tokio::test]
async fn cancel_interrupts_blocked_download_and_does_not_run_a_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let provider = FakeServer::start(vec![Reply::json(
        r#"{"data":[{"model_group":"vendor/model-a"}]}"#,
    )])
    .await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        success(json!({"file_id":"large","file_unique_id":"b","file_path":"images/p.jpg"}))
            .with_gate(gate.clone()),
        success(message(99, 7, "ok")),
    ])
    .await;
    let (stop, shutdown) = watch::channel(false);
    let (tx, rx) = Mailbox::new();
    let task = tokio::spawn(session::serve(
        chat(&server),
        options(dir.path(), &provider),
        rx,
        shutdown.clone(),
    ));
    tx.admit(photo());
    timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .unwrap();
    // Another chat in the same project must remain usable during the download.
    let other_server = FakeServer::start(vec![success(message(99, 8, "ok"))]).await;
    let other_provider = FakeServer::start(vec![Reply::json(
        r#"{"data":[{"model_group":"vendor/model-a"}]}"#,
    )])
    .await;
    let (other, rx) = Mailbox::new();
    let mut second = chat(&other_server);
    second.id = ChatId(8);
    let other_task = tokio::spawn(session::serve(
        second,
        options(dir.path(), &other_provider),
        rx,
        shutdown,
    ));
    other.admit(incoming(message(8, 8, "/status")));
    timeout(Duration::from_secs(5), other_server.wait_for_requests(1))
        .await
        .unwrap();
    let response = &other_server.requests()[0].body;
    assert_eq!(response["chat_id"], 8);
    assert!(
        response["text"]
            .as_str()
            .unwrap()
            .contains("Activity: Idle")
    );
    tx.admit(incoming(message(7, 7, "/cancel")));
    timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .unwrap();
    assert!(
        server.requests()[1].body["text"]
            .as_str()
            .unwrap()
            .contains("Cancelled")
    );
    gate.notify_one();
    stop.send_replace(true);
    timeout(Duration::from_secs(5), other_task)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !provider
            .requests()
            .iter()
            .any(|r| r.path.contains("completions"))
    );
}

#[tokio::test]
async fn rate_limited_delivery_retries_without_replaying_turn() {
    let server=FakeServer::start(vec![
        Reply::status(429,r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":0}}"#),
        success(message(99,7,"ok")),
    ]).await;
    chat(&server)
        .send(render::plain("result"), None)
        .await
        .unwrap();
    assert_eq!(server.requests().len(), 2);
}
