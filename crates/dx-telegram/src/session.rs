use std::{sync::Arc, time::Duration};

use dx_core::{AgentEvent, TurnFinishReason};
use dx_session::runtime::{
    self, OpenOptions, SessionEvents, SessionHandle,
    requests::{AttachmentInput, SideAnswerUpdate},
    stream::{EventKind, Origin},
};
use teloxide_core::{
    requests::Requester,
    types::{ChatAction, Message, UpdateKind},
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
            AgentEvent::Warning { .. } => return Some("Session warning: an operation may not have applied. Check /status and /model before continuing.".into()),
            AgentEvent::Error { .. } if !state.busy => return Some("Could not start the turn. Check the model, credentials and session state.".into()),
            AgentEvent::Error { .. } => self.failed = true,
            AgentEvent::TurnFinished { reason, .. } => {
                state.busy = false;
                let text = std::mem::take(&mut self.text);
                return Some(match reason {
                    TurnFinishReason::Cancelled => "Cancelled.".into(),
                    TurnFinishReason::Error => {
                        "Turn failed. Check the model, credentials and provider connection.".into()
                    }
                    TurnFinishReason::InputRequired => {
                        "Input required. Please retry the request.".into()
                    }
                    TurnFinishReason::Stop | TurnFinishReason::PlanPresented | TurnFinishReason::Length if !text.trim().is_empty() => text,
                    _ if self.failed => "Turn failed.".into(),
                    _ => format!("Turn finished: {reason:?}."),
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
                message: "private detail".into(),
            },
            &mut state,
        )
        .unwrap();
    assert!(!error.contains("private detail"));
}

enum Output {
    Plain(String),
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
            ..
        } = event.kind
            && let Some(answer) = turn.event(*event, &mut current)
            && out.try_send(Output::Markdown(answer)).is_err()
        {
            eprintln!("dx: Telegram output unavailable");
        }
        if changed || busy != current.busy {
            state.send_replace(current.clone());
        }
    }
}

async fn deliver(chat: Chat, mut rx: mpsc::Receiver<Output>) {
    while let Some(item) = rx.recv().await {
        let chunks = match item {
            Output::Plain(s) => render::plain(&s),
            Output::Markdown(s) => render::format(&s),
        };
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
                                if let Some(question)=pending.take(){question.retire(&chat).await;}
                            }
                            tick.reset_immediately();
                            continue;
                        }
                        Some(batch)=questions.recv(),if pending.is_none()=>{
                            pending=Pending::show(&chat,batch).await;
                            continue;
                        }
                        changed=btw.changed()=>{
                            if changed.is_err(){break;}
                            let value=btw.borrow_and_update().clone();
                            if value.epoch!=epoch{continue;}
                            match value.value{
                                Some(SideAnswerUpdate::Finished{answer,..})=>Output::Markdown(answer),
                                Some(SideAnswerUpdate::Failed{..})=>Output::Plain("Side question failed.".into()),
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
                                let _=out.send(Output::Plain("Input queue full. Please resend.".into())).await;
                                continue;
                            };
                            if let UpdateKind::CallbackQuery(q)=&update{
                                let _=chat.bot.answer_callback_query(q.id.clone()).await;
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
                            let snapshot=state.borrow().clone();
                            if m.reply_to_message().is_some(){
                                Output::Plain("No matching question. Send a new message instead.".into())
                            } else if text.starts_with('/') {
                                side_id+=1;
                                let activity=if pending.is_some(){"waiting for input"}else if snapshot.busy{"working"}else{"idle"};
                                Output::Plain(commands::dispatch(&h,text,side_id,activity).await.unwrap_or_else(|e|e))
                            } else {
                                match prepare_prompt(&chat,&h,m,limit,snapshot.busy).await {
                                    Ok(prompt)=>{ready=Some(prompt);break;},
                                    Err(error)=>Output::Plain(error),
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
                        let _=out.try_send(Output::Plain(error));
                    }
                    continue;
                },
            }
            let result = h.cancel_all().await;
            if let Some(q) = pending.take() {
                let _ = timeout(Duration::from_secs(2), q.retire(&chat)).await;
            }
            let _ = out.try_send(Output::Plain(
                result
                    .map(|_| "Cancellation requested.".into())
                    .unwrap_or_else(commands::error),
            ));
        }
    };
    tokio::select! {_=stop.changed()=>{},_=work=>{}}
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
