use futures_util::StreamExt;
use teloxide_core::{
    ApiError, Bot, RequestError, net::Download, payloads::SendMessageSetters, requests::Requester,
    types::*,
};
use tokio::time::sleep;

use crate::render::Chunk;

#[derive(Clone)]
pub(crate) struct Chat {
    pub bot: Bot,
    pub id: ChatId,
}

pub fn transient(error: &ApiError) -> bool {
    matches!(error,ApiError::Unknown(message) if ["internal server error","bad gateway","service unavailable","gateway timeout"].iter().any(|reason|message.to_ascii_lowercase().contains(reason)))
}

impl Chat {
    pub async fn send(
        &self,
        chunks: Vec<Chunk>,
        keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<MessageId, ()> {
        let mut last = None;
        let mut chunks = chunks
            .into_iter()
            .filter(|c| !c.text.trim().is_empty())
            .peekable();
        while let Some(mut chunk) = chunks.next() {
            let mut retries = 0;
            loop {
                let mut request = self
                    .bot
                    .send_message(self.id, &chunk.text)
                    .link_preview_options(LinkPreviewOptions {
                        is_disabled: true,
                        url: None,
                        prefer_small_media: false,
                        prefer_large_media: false,
                        show_above_text: false,
                    });
                if !chunk.entities.is_empty() {
                    request = request.entities(chunk.entities.clone());
                }
                if chunks.peek().is_none()
                    && let Some(keys) = &keyboard
                {
                    request = request.reply_markup(keys.clone());
                }
                match request.await {
                    Ok(message) => {
                        last = Some(message.id);
                        break;
                    }
                    Err(RequestError::RetryAfter(wait)) if retries < 3 => {
                        retries += 1;
                        sleep(wait.duration()).await;
                    }
                    Err(RequestError::Api(ref error)) if transient(error) && retries < 3 => {
                        sleep(std::time::Duration::from_secs(1 << retries)).await;
                        retries += 1;
                    }
                    Err(RequestError::Api(ApiError::CantParseEntities(_)))
                        if !chunk.entities.is_empty() =>
                    {
                        chunk.entities.clear()
                    }
                    Err(_) => {
                        eprintln!("dx: Telegram message delivery failed");
                        return Err(());
                    }
                }
            }
        }
        last.ok_or(())
    }

    pub async fn image(&self, message: &Message, limit: usize) -> Result<Vec<u8>, &'static str> {
        if message.media_group_id().is_some() {
            return Err("Send one image at a time, not an album.");
        }
        let meta = message
            .photo()
            .and_then(|photos| {
                photos
                    .iter()
                    .max_by_key(|p| u64::from(p.width) * u64::from(p.height))
            })
            .map(|p| &p.file)
            .or_else(|| {
                message
                    .document()
                    .filter(|d| d.mime_type.as_ref().is_some_and(|m| m.type_() == "image"))
                    .map(|d| &d.file)
            })
            .ok_or("Send text, a photo or an image file.")?;
        let limit = (limit / 4 * 3).min(20 * 1024 * 1024);
        let too_large = "Image exceeds the download or dx image size limit.";
        if meta.size != u32::MAX && meta.size as usize > limit {
            return Err(too_large);
        }
        let failed = "Could not download the image.";
        let file = self
            .bot
            .get_file(meta.id.clone())
            .await
            .map_err(|_| failed)?;
        let mut stream = self.bot.download_file_stream(&file.path);
        let mut bytes = Vec::new();
        while let Some(part) = stream.next().await {
            let part = part.map_err(|_| failed)?;
            if part.len() > limit - bytes.len() {
                return Err(too_large);
            }
            bytes.extend_from_slice(&part);
        }
        Ok(bytes)
    }
}
