use async_trait::async_trait;
use dx_core::question::{
    Question, QuestionAnswer, QuestionOutcome, QuestionRequest, QuestionRouter,
};
use teloxide_core::{payloads::EditMessageReplyMarkupSetters, requests::Requester, types::*};
use tokio::sync::{mpsc, oneshot};

use crate::{bot::Chat, render};

pub(crate) struct Router(pub mpsc::Sender<Batch>);

pub(crate) struct Batch {
    request: QuestionRequest,
    answers: Vec<QuestionAnswer>,
    reply: oneshot::Sender<QuestionOutcome>,
}

#[async_trait]
impl QuestionRouter for Router {
    async fn ask(&self, request: QuestionRequest) -> QuestionOutcome {
        let (reply, rx) = oneshot::channel();
        if self
            .0
            .send(Batch {
                request,
                answers: vec![],
                reply,
            })
            .await
            .is_ok()
            && let Ok(answer) = rx.await
        {
            return answer;
        }
        QuestionOutcome::Unavailable("Telegram question cancelled or undeliverable".into())
    }
}

pub(crate) struct Pending {
    batch: Batch,
    message: MessageId,
    selected: Vec<usize>,
}

fn keyboard(q: &Question, selected: &[usize]) -> InlineKeyboardMarkup {
    let mut keys = q
        .options
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let mark = if selected.contains(&i) { "✓ " } else { "" };
            vec![InlineKeyboardButton::callback(
                format!("{mark}{}", o.label),
                i.to_string(),
            )]
        })
        .collect::<Vec<_>>();
    if q.multi_select {
        keys.push(vec![InlineKeyboardButton::callback("Done", "done")]);
    }
    InlineKeyboardMarkup::new(keys)
}

impl Pending {
    pub fn closed(&self) -> bool {
        self.batch.reply.is_closed()
    }

    pub async fn show(chat: &Chat, batch: Batch) -> Option<Self> {
        if batch.reply.is_closed() {
            return None;
        }
        let index = batch.answers.len();
        let q = batch.request.questions.get(index)?;
        let mut text = format!(
            "❓ **Question {}/{}** · {}\n{}\n",
            index + 1,
            batch.request.questions.len(),
            q.header,
            q.question
        );
        for (i, o) in q.options.iter().enumerate() {
            text.push_str(&format!("\n{}. **{}** — {}", i + 1, o.label, o.description));
            if let Some(preview) = &o.preview {
                text.push('\n');
                text.push_str(preview);
            }
        }
        if q.multi_select {
            text.push_str("\n\n☑️ Toggle choices, then tap **Done**.");
        }
        text.push_str("\n💬 Reply to this message to add a custom answer.");
        let message = chat
            .send(render::format(&text), Some(keyboard(q, &[])))
            .await
            .ok()?;
        Some(Self {
            batch,
            message,
            selected: vec![],
        })
    }

    pub async fn retire(&self, chat: &Chat) {
        let _ = chat
            .bot
            .edit_message_reply_markup(chat.id, self.message)
            .await;
    }

    pub async fn answer(mut self, chat: &Chat, update: &UpdateKind) -> Option<Self> {
        let q = &self.batch.request.questions[self.batch.answers.len()];
        let custom = match update {
            UpdateKind::CallbackQuery(c)
                if c.regular_message().map(|m| m.id) == Some(self.message) =>
            {
                let Some(data) = c.data.as_deref() else {
                    return Some(self);
                };
                if let Ok(index) = data.parse::<usize>()
                    && index < q.options.len()
                {
                    if self.selected.contains(&index) {
                        self.selected.retain(|i| *i != index);
                    } else {
                        self.selected.push(index);
                        self.selected.sort_unstable();
                    }
                    if q.multi_select {
                        let _ = chat
                            .bot
                            .edit_message_reply_markup(chat.id, self.message)
                            .reply_markup(keyboard(q, &self.selected))
                            .await;
                        return Some(self);
                    }
                } else if data != "done" || !q.multi_select || self.selected.is_empty() {
                    return Some(self);
                }
                None
            }
            UpdateKind::Message(m)
                if m.reply_to_message().map(|r| r.id) == Some(self.message)
                    && m.text().is_some_and(|s| !s.trim().is_empty()) =>
            {
                m.text().map(str::to_owned)
            }
            _ => {
                let _ = chat
                    .send(
                        render::format(
                            "👉 Tap a choice or reply directly to the current question.",
                        ),
                        None,
                    )
                    .await;
                return Some(self);
            }
        };
        self.retire(chat).await;
        self.batch.answers.push(QuestionAnswer {
            header: q.header.clone(),
            question: q.question.clone(),
            selected: self.selected,
            custom,
        });
        if self.batch.answers.len() == self.batch.request.questions.len() {
            let _ = self
                .batch
                .reply
                .send(QuestionOutcome::Answered(self.batch.answers));
            None
        } else {
            Self::show(chat, self.batch).await
        }
    }
}
