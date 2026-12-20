mod support;

use std::{sync::Arc, time::Duration};

use dx_core::{AgentError, agent::TurnFinish, event::AgentEvent};
use dx_session::{
    OpenTarget, Prompt, SessionError, SessionEvents, SessionId, open,
    runtime::stream::{EventKind, SessionTransition},
};
use support::{Project, text};
use tokio::sync::Notify;

async fn transcript(mut events: SessionEvents, tag: &str, other: &str) -> String {
    let mut output = String::new();
    let mut files = Vec::new();
    while let Some(record) = events.recv().await {
        if let EventKind::Agent { event, .. } = record.kind {
            match *event {
                AgentEvent::TextDelta { text, .. } => output.push_str(&text),
                AgentEvent::ToolResult { tool, content, .. } if tool == "read_file" => {
                    files.push(content)
                }
                _ => {}
            }
        }
    }
    assert_eq!(files.len(), 1);
    assert!(files[0].contains(&format!("{tag}-bytes")));
    assert!(!files[0].contains(other));
    output
}

async fn check_resume(project: &Project, id: &str, tag: &str, other: &str) {
    let (session, mut events) =
        open(project.options(OpenTarget::Resume(SessionId::parse(id).unwrap())))
            .await
            .unwrap();
    assert_eq!(session.startup_info().session_id, id);
    loop {
        if let EventKind::Transition(SessionTransition::HistoryRestored { entries }) =
            events.recv().await.unwrap().kind
        {
            let history = entries
                .into_iter()
                .map(|entry| entry.text)
                .collect::<String>();
            assert!(history.contains(&format!("{tag}-prompt")));
            assert!(history.contains(&format!("{tag}-bytes")));
            if tag == "beta9" {
                assert!(history.contains("beta9-second"));
            }
            assert!(!history.contains(other));
            break;
        }
    }
    session.shutdown().await.unwrap();
}

#[tokio::test]
async fn independent_roots_survive_peer_cancellation() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let temp = tempfile::tempdir().unwrap();
        let gate = Arc::new(Notify::new());
        let left = Project::new(
            temp.path(),
            "alpha9",
            vec![text("late").with_gate(gate.clone())],
        )
        .await;
        let right = Project::new(
            temp.path(),
            "beta9",
            vec![text("beta9-first"), text("beta9-second")],
        )
        .await;
        let new = OpenTarget::New { lazy: false };
        let (a, events_a) = open(left.options(new.clone())).await.unwrap();
        let (b, events_b) = open(right.options(new)).await.unwrap();
        let id_a = &a.startup_info().session_id;
        let id_b = &b.startup_info().session_id;
        assert_ne!(id_a, id_b);

        // A's file read is complete and its follow-up reply is held. Leave its
        // receiver entirely unpolled while B calls the same tool on its own root.
        let ticket = a.submit(Prompt::new("alpha9-prompt")).await.unwrap();
        left.server.wait_for_requests(3).await;
        let output_b = tokio::spawn(transcript(events_b, "beta9", "alpha9"));
        let first = b.submit(Prompt::new("beta9-prompt")).await.unwrap();
        assert_eq!(first.finish().await.unwrap().finish, TurnFinish::Stop);
        a.cancel().await.unwrap();
        let output_a = tokio::spawn(transcript(events_a, "alpha9", "beta9"));
        assert!(matches!(
            ticket.finish().await,
            Err(SessionError::Agent(AgentError::Cancelled))
        ));
        gate.notify_one();
        let second = b.submit(Prompt::new("beta9-followup")).await.unwrap();
        assert_eq!(second.finish().await.unwrap().finish, TurnFinish::Stop);

        for (project, tag, other) in [(&left, "alpha9", "beta9"), (&right, "beta9", "alpha9")] {
            let requests = project.server.requests();
            for request in &requests[1..] {
                assert!(request.raw_body.contains(&format!("{tag}-instructions")));
                assert!(request.raw_body.contains(&format!("{tag}-prompt")));
                assert!(!request.raw_body.contains(other));
            }
            assert!(
                requests[2].body["messages"].as_array().unwrap().iter().any(
                    |message| message["role"] == "tool"
                        && message["content"]
                            .to_string()
                            .contains(&format!("{tag}-bytes"))
                )
            );
        }

        a.shutdown().await.unwrap();
        b.shutdown().await.unwrap();
        assert_eq!(output_a.await.unwrap(), "");
        assert_eq!(output_b.await.unwrap(), "beta9-firstbeta9-second");
        check_resume(&left, id_a, "alpha9", "beta9").await;
        check_resume(&right, id_b, "beta9", "alpha9").await;
    })
    .await
    .expect("peer cancellation and resume must make progress");
}
