use std::{sync::Arc, time::Duration};

use dx_core::{AgentEvent, TurnFinishReason, error::provider_failure_message};
use dx_session::runtime::{
    self, OpenOptions, SessionEvents, SessionHandle,
    requests::{AttachmentInput, SideAnswerUpdate},
    stream::{EventKind, Origin},
    subscriptions::ReasoningSnapshot,
};
use teloxide_core::{
    requests::Requester,
    types::{
        CallbackQuery, ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, Message, MessageId,
        UpdateKind,
    },
};
use tokio::{
    sync::{mpsc, watch},
    time::{interval, timeout},
};

use crate::{
    bot::Chat,
    commands,
    question::{Pending, Router},
    render,
};

#[derive(Default, Clone)]
struct State {
    epoch: u64,
    busy: bool,
}

#[derive(Default)]
struct Turn {
    text: String,
    failed: bool,
    reported_error: bool,
}

fn safe_text(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .split('\n')
        .map(dx_session::text::terminal_safe_line)
        .collect::<Vec<_>>()
        .join("\n")
}

impl Turn {
    fn event(&mut self, event: AgentEvent, state: &mut State) -> Option<String> {
        match event {
            AgentEvent::TurnStarted { .. } => {
                *self = Self::default();
                state.busy = true;
            }
            AgentEvent::ModelStarted { .. } => self.text.clear(),
            AgentEvent::TextCompleted { text } | AgentEvent::PlanPresented { plan: text } => {
                self.text = text
            }
            AgentEvent::Warning { message } => {
                return Some(format!("⚠️ **Warning**\n{}", safe_text(&message)));
            }
            AgentEvent::CompactionFailed { message } => {
                return Some(format!(
                    "⚠️ **Compaction warning**\n{}",
                    safe_text(&message)
                ));
            }
            AgentEvent::InputRequired { kind, detail } => {
                return Some(format!(
                    "❓ **Input required** ({})\n{}",
                    kind.as_str(),
                    safe_text(&detail)
                ));
            }
            AgentEvent::Error { message } => {
                if state.busy {
                    self.failed = true;
                }
                self.reported_error = true;
                return Some(format!("❌ **Error**\n{}", safe_text(&message)));
            }
            AgentEvent::TurnFinished { reason, .. } => {
                state.busy = false;
                let text = std::mem::take(&mut self.text);
                if reason == TurnFinishReason::Error && self.reported_error {
                    return None;
                }
                return Some(match reason {
                    TurnFinishReason::Cancelled => "🛑 Cancelled.".into(),
                    TurnFinishReason::Error => {
                        "❌ **Turn failed**\nCheck the model, credentials and provider connection."
                            .into()
                    }
                    TurnFinishReason::InputRequired => {
                        "⚠️ Input required. Please retry the request.".into()
                    }
                    TurnFinishReason::Stop
                    | TurnFinishReason::PlanPresented
                    | TurnFinishReason::Length
                        if !text.trim().is_empty() =>
                    {
                        text
                    }
                    _ if self.failed => "❌ Turn failed.".into(),
                    _ => format!("✅ Turn finished: {reason:?}."),
                });
            }
            _ => {}
        }
        None
    }
}

#[test]
fn interrupted_step_is_not_a_final_answer() {
    let mut turn = Turn::default();
    let mut state = State::default();
    turn.event(
        AgentEvent::TextCompleted {
            text: "intermediate".into(),
        },
        &mut state,
    );
    let response = turn
        .event(
            AgentEvent::TurnFinished {
                turn: 1,
                reason: TurnFinishReason::MaxSteps,
            },
            &mut state,
        )
        .unwrap();
    assert!(!response.contains("intermediate"));
    let error = turn
        .event(
            AgentEvent::Error {
                message: "runtime detail".into(),
            },
            &mut state,
        )
        .unwrap();
    assert!(error.contains("runtime detail"));
    let warning = turn
        .event(
            AgentEvent::Warning {
                message: "model change deferred".into(),
            },
            &mut state,
        )
        .unwrap();
    assert!(warning.contains("model change deferred"));
    let detail = turn
        .event(
            AgentEvent::Error {
                message: "first line\nsecond line\u{1b}[31m".into(),
            },
            &mut state,
        )
        .unwrap();
    assert!(detail.contains("first line\nsecond line"));
    assert!(!detail.contains("\\x0A"));
    assert!(detail.contains("\\x1B"));
}

enum Output {
    Markdown(String),
}

async fn pump(mut events: SessionEvents, state: watch::Sender<State>, out: mpsc::Sender<Output>) {
    let mut turn = Turn::default();
    let mut current = State::default();
    while let Some(event) = events.recv().await {
        if event.epoch < current.epoch {
            continue;
        }
        let changed = current.epoch != event.epoch;
        if changed {
            current = State {
                epoch: event.epoch,
                ..State::default()
            };
            turn = Turn::default();
        }
        let busy = current.busy;
        if let EventKind::Agent {
            origin: Origin::Root,
            event,
            failure,
            ..
        } = event.kind
        {
            let mut event = *event;
            if let Some(failure) = failure
                && let AgentEvent::Error { message } = &mut event
            {
                *message = provider_failure_message(failure.route(), failure.category());
            }
            if let Some(answer) = turn.event(event, &mut current)
                && out.try_send(Output::Markdown(answer)).is_err()
            {
                eprintln!("dx: Telegram output unavailable");
            }
        }
        if changed || busy != current.busy {
            state.send_replace(current.clone());
        }
    }
}

async fn deliver(chat: Chat, mut rx: mpsc::Receiver<Output>) {
    while let Some(item) = rx.recv().await {
        let Output::Markdown(s) = item;
        let chunks = render::format(&s);
        let _ = chat.send(chunks, None).await;
    }
}

pub struct Inbox {
    pub input: mpsc::Receiver<(u64, Option<UpdateKind>)>,
    pub cancel: watch::Receiver<u64>,
}

pub async fn serve(
    chat: Chat,
    mut options: OpenOptions,
    mut inbox: Inbox,
    mut stop: watch::Receiver<bool>,
) {
    let limit = options.settings.max_image_encoded_bytes;
    let (router, mut questions) = mpsc::channel(8);
    options.capabilities.questions = Some(Arc::new(Router(router)));
    let (h, events) = match runtime::open(options).await {
        Ok(pair) => pair,
        Err(_) => {
            let _ = chat
                .send(
                    render::plain("Unable to open dx. Check local settings."),
                    None,
                )
                .await;
            return;
        }
    };
    for warning in h.warnings() {
        eprintln!(
            "dx: warning: {}",
            dx_session::text::terminal_safe_line(warning)
        );
    }
    let (out, rx) = mpsc::channel(32);
    let delivery = tokio::spawn(deliver(chat.clone(), rx));
    let (tx, mut state) = watch::channel(State::default());
    let events = tokio::spawn(pump(events, tx, out.clone()));
    let mut pending: Option<Pending> = None;
    let mut reasoning_menu: Option<MessageId> = None;
    let mut btw = h.watch_btw();
    let mut tick = interval(Duration::from_secs(4));
    let mut side_id = 0;
    let work = async {
        loop {
            let generation = *inbox.cancel.borrow();
            let mut ready = None;
            let process = async {
                runtime::wait_discovery_ready(&h).await;
                let Ok(context) = commands::fresh(h.watch_context()).await else {
                    return;
                };
                let mut epoch = context.epoch;
                loop {
                    let item = tokio::select! {
                        changed=state.changed()=>{
                            if changed.is_err(){break;}
                            let next=state.borrow_and_update().epoch;
                            if next!=epoch || pending.as_ref().is_some_and(Pending::closed) {
                                epoch=next;
                                retire_menu(&chat,&mut reasoning_menu).await;
                                if let Some(question)=pending.take(){question.retire(&chat).await;}
                            }
                            tick.reset_immediately();
                            continue;
                        }
                        Some(batch)=questions.recv(),if pending.is_none()=>{
                            retire_menu(&chat,&mut reasoning_menu).await;
                            pending=Pending::show(&chat,batch).await;
                            continue;
                        }
                        changed=btw.changed()=>{
                            if changed.is_err(){break;}
                            let value=btw.borrow_and_update().clone();
                            if value.epoch!=epoch{continue;}
                            match value.value{
                                Some(SideAnswerUpdate::Finished{answer,..})=>Output::Markdown(answer),
                                Some(SideAnswerUpdate::Failed{..})=>Output::Markdown("❌ **Side question failed.**".into()),
                                _=>continue,
                            }
                        }
                        _=tick.tick()=>{
                            if pending.as_ref().is_some_and(Pending::closed) {
                                if let Some(q)=pending.take(){q.retire(&chat).await;}
                            }else if pending.is_none() && state.borrow().busy {
                                let _=timeout(Duration::from_secs(2),chat.bot.send_chat_action(chat.id,ChatAction::Typing)).await;
                            }
                            continue;
                        }
                        update=inbox.input.recv()=>{
                            let Some((stamp,update))=update else {break;};
                            if stamp!=generation {continue;}
                            let Some(update)=update else {
                                let _=out.send(Output::Markdown("⚠️ **Input queue full.** Please resend your message.".into())).await;
                                continue;
                            };
                            if let UpdateKind::CallbackQuery(q)=&update{
                                let _=chat.bot.answer_callback_query(q.id.clone()).await;
                                if q.data.as_deref().is_some_and(|d|d.starts_with("r:")) {
                                    if let Some(feedback)=handle_reasoning_callback(&chat,&h,q,&mut reasoning_menu).await {
                                        let _=out.send(Output::Markdown(feedback)).await;
                                    }
                                    continue;
                                }
                            }
                            let message=match &update {UpdateKind::Message(m)=>Some(m),_=>None};
                            let text=message.and_then(Message::text).unwrap_or_default();
                            if let Some(question)=pending.take(){
                                if question.closed() {question.retire(&chat).await;}
                                else if !text.starts_with('/') || message.is_some_and(|m|m.reply_to_message().is_some()) {
                                    pending=question.answer(&chat,&update).await;
                                    continue;
                                } else {pending=Some(question);}
                            }
                            let Some(m)=message else {continue;};
                            retire_menu(&chat,&mut reasoning_menu).await;
                            let snapshot=state.borrow().clone();
                            if m.reply_to_message().is_some(){
                                Output::Markdown("⚠️ **No matching question.** Send a new message instead.".into())
                            } else if text.trim()=="/reasoning" {
                                match commands::reasoning_menu(&h).await {
                                    Ok((body,options))=>{
                                        let keys=options.into_iter().map(|(data,label)|vec![InlineKeyboardButton::callback(label,data)]).collect::<Vec<_>>();
                                        match chat.send(render::format(&body),Some(InlineKeyboardMarkup::new(keys))).await {
                                            Ok(id)=>{reasoning_menu=Some(id);continue;}
                                            Err(())=>Output::Markdown("⚠️ Could not show reasoning choices.".into()),
                                        }
                                    }
                                    Err(error)=>Output::Markdown(format!("⚠️ {error}")),
                                }
                            } else if text.starts_with('/') {
                                side_id+=1;
                                let activity=if pending.is_some(){"waiting for input"}else if snapshot.busy{"working"}else{"idle"};
                                Output::Markdown(commands::dispatch(&h,text,side_id,activity).await.unwrap_or_else(|e|format!("❌ {e}")))
                            } else {
                                match prepare_prompt(&chat,&h,m,limit,snapshot.busy).await {
                                    Ok(prompt)=>{ready=Some(prompt);break;},
                                    Err(error)=>Output::Markdown(format!("❌ {error}")),
                                }
                            }
                        }
                    };
                    if out.send(item).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                changed=inbox.cancel.changed()=>if changed.is_err(){break;},
                _=process=>{
                    let Some(prompt)=ready else {break;};
                    // Once submitted, wait for the actor to register the turn token.
                    // Dropping the acknowledgement could let /cancel miss that turn.
                    if let Err(error)=admit(&h,prompt).await {
                        let _=out.try_send(Output::Markdown(format!("❌ {error}")));
                    }
                    continue;
                },
            }
            let result = h.cancel_all().await;
            if let Some(q) = pending.take() {
                let _ = timeout(Duration::from_secs(2), q.retire(&chat)).await;
            }
            let message = match result {
                Ok(()) => "🛑 **Cancelled.** Requested cancellation.".to_owned(),
                Err(error) => format!("❌ {}", commands::error(error)),
            };
            let _ = out.try_send(Output::Markdown(message));
        }
    };
    tokio::select! {_=stop.changed()=>{},_=work=>{}}
    retire_menu(&chat, &mut reasoning_menu).await;
    drop(pending);
    drop(questions);
    let _ = h.cancel_all().await;
    if h.shutdown().await.is_err() {
        eprintln!("dx: Telegram session shutdown failed");
    }
    let _ = events.await;
    drop(out);
    let mut delivery = delivery;
    if timeout(Duration::from_secs(2), &mut delivery)
        .await
        .is_err()
    {
        delivery.abort();
    }
}

async fn retire_menu(chat: &Chat, menu: &mut Option<MessageId>) {
    if let Some(id) = menu.take() {
        let _ = chat.bot.edit_message_reply_markup(chat.id, id).await;
    }
}

async fn handle_reasoning_callback(
    chat: &Chat,
    h: &SessionHandle,
    q: &CallbackQuery,
    menu: &mut Option<MessageId>,
) -> Option<String> {
    let data = q.data.as_deref()?;
    let (epoch, label) = commands::reasoning_callback(data)?;
    if menu.as_ref() != q.regular_message().map(|m| &m.id) {
        return Some("⚠️ That reasoning menu is outdated. Run `/reasoning` again.".into());
    }
    let context = commands::fresh(h.watch_context()).await.ok()?;
    if context.epoch != epoch {
        retire_menu(chat, menu).await;
        return Some("⚠️ That reasoning menu is outdated. Run `/reasoning` again.".into());
    }
    let Ok(reasoning) = commands::fresh(h.watch_reasoning()).await else {
        return Some("⚠️ Could not read reasoning choices.".into());
    };
    let ReasoningSnapshot::Loaded { levels } = reasoning.value else {
        return Some("⚠️ Model capabilities are pending.".into());
    };
    let Some(effort) = dx_session::interactive::reasoning_choice(label, &levels) else {
        return Some(
            "⚠️ That reasoning level is no longer available. Run `/reasoning` again.".into(),
        );
    };
    match h.set_reasoning_effort(effort).await {
        Ok(()) => {
            let id = menu.take()?;
            let message = format!("🧠 Reasoning set to {}.", commands::reasoning_label(effort));
            let edited = chat
                .bot
                .edit_message_text(chat.id, id, &message)
                .await
                .is_ok();
            let _ = chat.bot.edit_message_reply_markup(chat.id, id).await;
            if edited {
                None
            } else {
                Some(format!(
                    "🧠 **Reasoning** set to **{}**.",
                    commands::reasoning_label(effort)
                ))
            }
        }
        Err(error) => Some(format!("❌ {}", commands::error(error))),
    }
}

enum Prepared {
    Text(String),
    Image {
        epoch: u64,
        bytes: Vec<u8>,
        caption: String,
    },
}

async fn prepare_prompt(
    chat: &Chat,
    h: &SessionHandle,
    m: &Message,
    limit: usize,
    busy: bool,
) -> Result<Prepared, String> {
    if let Some(text) = m.text() {
        return Ok(Prepared::Text(text.into()));
    }
    if busy {
        return Err("Send images when idle; use text to steer.".into());
    }
    let epoch = commands::fresh(h.watch_context()).await?.epoch;
    let bytes = chat.image(m, limit).await?;
    let caption = m
        .caption()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Describe this image.")
        .to_owned();
    Ok(Prepared::Image {
        epoch,
        bytes,
        caption,
    })
}

async fn admit(h: &SessionHandle, prompt: Prepared) -> Result<(), String> {
    let (epoch, bytes, caption) = match prompt {
        Prepared::Text(text) => return h.steer(text).await.map_err(commands::error),
        Prepared::Image {
            epoch,
            bytes,
            caption,
        } => (epoch, bytes, caption),
    };
    let id = h
        .attach(
            epoch,
            AttachmentInput::Bytes {
                bytes,
                media_type: None,
            },
        )
        .await
        .map_err(commands::error)?;
    if let Err(error) = h
        .submit_if_idle(runtime::Prompt::new(caption).with_attachments(vec![id.clone()]))
        .await
    {
        let _ = h.remove_attachment(id).await;
        return Err(commands::error(error));
    }
    Ok(())
}
