//! Private Telegram frontend for dx.

mod bot;
mod commands;
mod question;
mod render;
mod session;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use dx_session::runtime::{OpenOptions, termination_signal};
use teloxide_core::{
    Bot, RequestError,
    payloads::{GetUpdatesSetters, SetMyCommandsSetters},
    requests::Requester,
    types::*,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::{sleep, timeout},
};

pub fn valid_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, key)| {
        id.parse::<std::num::NonZeroU64>().is_ok()
            && id.bytes().all(|b| b.is_ascii_digit())
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

fn authorized(update: &UpdateKind, me: UserId, users: &HashSet<u64>) -> Option<ChatId> {
    let (sender, message) = match update {
        UpdateKind::Message(m) => (m.from.as_ref()?, m),
        UpdateKind::CallbackQuery(q) => {
            let m = q.regular_message()?;
            if m.from.as_ref()?.id != me {
                return None;
            }
            (&q.from, m)
        }
        _ => return None,
    };
    (message.chat.is_private()
        && !sender.is_bot
        && users.contains(&sender.id.0)
        && message.chat.id.0.try_into().ok() == Some(sender.id.0)
        && message.forward_origin().is_none()
        && message.via_bot.is_none()
        && message.sender_chat.is_none())
    .then_some(message.chat.id)
}

pub async fn run(token: String, users: HashSet<u64>, options: impl Fn() -> OpenOptions) -> i32 {
    // Teloxide's reqwest 0.12 requires an explicitly installed provider.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let Ok(client) = teloxide_core::net::default_reqwest_settings()
        .redirect(telegram_reqwest::redirect::Policy::none())
        .build()
    else {
        eprintln!("dx: cannot initialize Telegram HTTP client");
        return 1;
    };
    let bot = Bot::with_client(token, client);
    let mut tasks = JoinSet::new();
    let (stop, shutdown) = watch::channel(false);
    let result = tokio::select! {
        code=termination_signal()=>code,
        error=poll(bot,users,options,&mut tasks,shutdown)=>{
            eprintln!("dx: {error}");
            1
        }
    };
    stop.send_replace(true);
    if timeout(Duration::from_secs(15), tasks.join_all())
        .await
        .is_err()
    {
        eprintln!("dx: timed out shutting down Telegram sessions");
    }
    result
}

struct Mailbox {
    input: mpsc::Sender<(u64, Option<UpdateKind>)>,
    cancel: watch::Sender<u64>,
}

impl Mailbox {
    fn new() -> (Self, session::Inbox) {
        let (input, rx) = mpsc::channel(33);
        let (cancel, priority) = watch::channel(0);
        (
            Self { input, cancel },
            session::Inbox {
                input: rx,
                cancel: priority,
            },
        )
    }

    fn admit(&self, update: UpdateKind) {
        if matches!(&update, UpdateKind::Message(m) if m.reply_to_message().is_none() && m.text().map(str::trim)==Some("/cancel"))
        {
            self.cancel.send_modify(|generation| *generation += 1);
            return;
        }
        // Reserve one slot for an explicit overload notice. A cancellation
        // supersedes all queued input from the previous generation.
        let generation = *self.cancel.borrow();
        let item = (self.input.capacity() > 1).then_some(update);
        if self.input.try_send((generation, item)).is_err() {
            eprintln!("dx: Telegram input unavailable; update rejected");
        }
    }
}

async fn poll(
    bot: Bot,
    users: HashSet<u64>,
    options: impl Fn() -> OpenOptions,
    tasks: &mut JoinSet<()>,
    shutdown: watch::Receiver<bool>,
) -> &'static str {
    let mut retries = 0;
    let me = loop {
        match bot.get_me().await {
            Ok(me) => break me,
            Err(RequestError::RetryAfter(wait)) if retries < 3 => sleep(wait.duration()).await,
            Err(RequestError::Api(error)) if !bot::transient(&error) => {
                return "Telegram refused bot identity verification; check the token";
            }
            Err(_) if retries < 3 => sleep(Duration::from_secs(1 << retries)).await,
            Err(_) => return "cannot verify Telegram bot; check the token and connection",
        }
        retries += 1;
    };
    if bot
        .set_my_commands(commands::bot_commands())
        .scope(BotCommandScope::AllPrivateChats)
        .await
        .is_err()
    {
        eprintln!("dx: could not publish the Telegram command menu");
    }
    let mut chats: HashMap<ChatId, Mailbox> = HashMap::new();
    // Discard everything through the newest pre-launch update, just once.
    let mut offset = -1;
    let mut delay = 1;
    loop {
        let response = bot
            .get_updates()
            .offset(offset)
            .timeout(if offset < 0 { 0 } else { 10 })
            .allowed_updates([AllowedUpdate::Message, AllowedUpdate::CallbackQuery])
            .await;
        let updates = match response {
            Ok(updates) => updates,
            Err(RequestError::RetryAfter(wait)) => {
                sleep(wait.duration()).await;
                continue;
            }
            Err(RequestError::Api(error)) if !bot::transient(&error) => {
                return "Telegram polling refused; check token, webhook and competing pollers";
            }
            Err(_) => {
                eprintln!("dx: Telegram polling interrupted; retrying");
                sleep(Duration::from_secs(delay)).await;
                delay = (delay * 2).min(30);
                continue;
            }
        };
        delay = 1;
        if offset < 0 {
            offset = updates.last().map_or(0, |u| u.id.as_offset());
            eprintln!("dx: Telegram bot ready");
            continue;
        }
        for update in updates {
            let next = update.id.as_offset();
            if next <= offset {
                continue;
            }
            let Some(chat) = authorized(&update.kind, me.id, &users) else {
                offset = next;
                continue;
            };
            if chats.get(&chat).is_some_and(|mail| mail.input.is_closed()) {
                chats.remove(&chat);
            }
            if !chats.contains_key(&chat) && matches!(update.kind, UpdateKind::CallbackQuery(_)) {
                offset = next;
                continue;
            }
            let tx = chats.entry(chat).or_insert_with(|| {
                let (tx, rx) = Mailbox::new();
                tasks.spawn(session::serve(
                    bot::Chat {
                        bot: bot.clone(),
                        id: chat,
                    },
                    options(),
                    rx,
                    shutdown.clone(),
                ));
                tx
            });
            tx.admit(update.kind);
            offset = next;
        }
        while let Some(result) = tasks.try_join_next() {
            if result.is_err() {
                return "Telegram session task failed";
            }
        }
    }
}

#[cfg(test)]
mod integration;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn token_cannot_change_request_path() {
        assert!(valid_token("123:abc-DEF_4"));
        for value in ["", ":key", "1:", "1:/abc", "1:foo?key", "1:abc\n"] {
            assert!(!valid_token(value));
        }
    }

    #[test]
    fn formatted_chunks_preserve_unicode() {
        let body = "🙂<&>".repeat(3000);
        let chunks = render::format(&format!("\x60\x60\x60rust\n{body}\n\x60\x60\x60"));
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.text.encode_utf16().count() <= 4096));
        assert_eq!(
            chunks
                .into_iter()
                .map(|c| c.text)
                .collect::<String>()
                .trim_end(),
            body
        );
    }
}
