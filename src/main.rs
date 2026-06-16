use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::fmt::Display;

// ─── Telegram API types ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct TgResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Update {
    update_id: i64,
    message: Option<Message>,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)]
struct Message {
    message_id: i64,
    chat: Chat,
    from: Option<User>,
    text: Option<String>,
    photo: Option<Vec<PhotoSize>>,
}

#[derive(Debug, Deserialize, Clone)]
struct Chat {
    id: i64,
}

#[derive(Debug, Deserialize, Clone)]
#[allow(dead_code)]
struct User {
    id: i64,
    first_name: String,
}

#[derive(Debug, Deserialize, Clone)]
struct PhotoSize {
    file_id: String,
    width: i32,
    height: i32,
}

// ─── Session state ─────────────────────────────────────────────────────────────
//
// هر کاربر در حال ساختن یه RichMessage هست.
// بلاک‌ها رو جمع می‌کنیم و آخرش با /send می‌فرستیم.

#[derive(Debug, Clone, Default)]
struct Session {
    blocks: Vec<Value>, // InputRichBlock objects
    waiting_for: Option<WaitingFor>,
}

#[derive(Debug, Clone)]
enum WaitingFor {
    TableHeader,
    TableHeaderData(Vec<String>),
    ListItems { ordered: bool },
    BlockquoteText,
}

// ─── Bot struct ────────────────────────────────────────────────────────────────

struct Bot {
    token: String,
    client: reqwest::Client,
    sessions: HashMap<i64, Session>, // chat_id → session
}

impl Bot {
    fn new(token: String) -> Self {
        Self {
            token,
            client: reqwest::Client::new(),
            sessions: HashMap::new(),
        }
    }

    fn api_url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{}", self.token, method)
    }

    fn redact_error(&self, err: impl Display) -> String {
        err.to_string().replace(&self.token, "<redacted>")
    }

    // ── Low-level API calls ──────────────────────────────────────────────────

    async fn get_updates(&self, offset: i64) -> anyhow::Result<Vec<Update>> {
        let url = self.api_url("getUpdates");
        let resp: TgResponse<Vec<Update>> = self
            .client
            .get(&url)
            .query(&[
                ("offset", offset.to_string()),
                ("timeout", "30".to_string()),
            ])
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("getUpdates request failed: {}", self.redact_error(e)))?
            .json()
            .await
            .map_err(|e| anyhow::anyhow!("getUpdates response parse failed: {}", self.redact_error(e)))?;
        Ok(resp.result.unwrap_or_default())
    }

    async fn send_message(&self, chat_id: i64, text: &str) -> anyhow::Result<()> {
        let url = self.api_url("sendMessage");
        self.client
            .post(&url)
            .json(&json!({
                "chat_id": chat_id,
                "text": text,
                "parse_mode": "HTML"
            }))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sendMessage request failed: {}", self.redact_error(e)))?;
        Ok(())
    }

    /// ارسال Rich Message از طریق sendRichMessage (Bot API 10.1)
    async fn send_rich_message(&self, chat_id: i64, blocks: &[Value]) -> anyhow::Result<()> {
        let url = self.api_url("sendRichMessage");
        let html = self.blocks_to_html(blocks);
        if html.trim().is_empty() {
            anyhow::bail!("rich message has no supported content");
        }

        let body = json!({
            "chat_id": chat_id,
            "rich_message": {
                "html": html,
                "is_rtl": true
            }
        });

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sendRichMessage request failed: {}", self.redact_error(e)))?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            log::error!("sendRichMessage failed: {}", text);
            anyhow::bail!("sendRichMessage failed: {}", text);
        }

        log::info!("sendRichMessage OK: {}", text);
        Ok(())
    }

    async fn send_regular_photo_message(
        &self,
        chat_id: i64,
        file_id: &str,
        caption: Option<&str>,
    ) -> anyhow::Result<()> {
        let url = self.api_url("sendPhoto");
        let mut body = json!({
            "chat_id": chat_id,
            "photo": file_id
        });

        if let Some(caption) = caption {
            body["caption"] = json!(caption);
        }

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sendPhoto request failed: {}", self.redact_error(e)))?;

        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            log::error!("sendPhoto failed: {}", text);
            anyhow::bail!("sendPhoto failed: {}", text);
        }

        log::info!("sendPhoto OK: {}", text);
        Ok(())
    }

    async fn send_photo_blocks(&self, chat_id: i64, blocks: &[Value]) -> anyhow::Result<()> {
        for block in blocks {
            if block["type"].as_str() != Some("RichBlockPhoto") {
                continue;
            }

            let Some(file_id) = block["photo"]["file_id"].as_str() else {
                continue;
            };

            let caption = block
                .get("caption")
                .and_then(|caption| caption["text"]["text"].as_str());

            self.send_regular_photo_message(chat_id, file_id, caption).await?;
        }

        Ok(())
    }

    // ─── Rich block builders ─────────────────────────────────────────────────

    /// متن ساده با فرمت (bold/italic/…)
    fn make_paragraph(text: &str, format: Option<&str>) -> Value {
        let rich_text = match format {
            Some("bold") => json!({ "type": "RichTextBold", "text": { "type": "RichTextPlain", "text": text } }),
            Some("italic") => json!({ "type": "RichTextItalic", "text": { "type": "RichTextPlain", "text": text } }),
            Some("underline") => json!({ "type": "RichTextUnderline", "text": { "type": "RichTextPlain", "text": text } }),
            Some("strikethrough") => json!({ "type": "RichTextStrikethrough", "text": { "type": "RichTextPlain", "text": text } }),
            Some("code") => json!({ "type": "RichTextCode", "text": { "type": "RichTextPlain", "text": text } }),
            Some("spoiler") => json!({ "type": "RichTextSpoiler", "text": { "type": "RichTextPlain", "text": text } }),
            _ => json!({ "type": "RichTextPlain", "text": text }),
        };

        json!({
            "type": "RichBlockParagraph",
            "text": rich_text
        })
    }

    fn make_heading(text: &str, level: u8) -> Value {
        json!({
            "type": "RichBlockSectionHeading",
            "level": level,
            "text": { "type": "RichTextPlain", "text": text }
        })
    }

    fn make_photo(file_id: &str, caption: Option<&str>) -> Value {
        let mut block = json!({
            "type": "RichBlockPhoto",
            "photo": { "type": "InputFileId", "file_id": file_id }
        });
        if let Some(cap) = caption {
            block["caption"] = json!({
                "type": "RichBlockCaption",
                "text": { "type": "RichTextPlain", "text": cap }
            });
        }
        block
    }

    fn make_photo_url(url: &str, caption: Option<&str>) -> Value {
        let mut block = json!({
            "type": "RichBlockPhoto",
            "photo": { "type": "InputFileUrl", "url": url }
        });
        if let Some(cap) = caption {
            block["caption"] = json!({
                "type": "RichBlockCaption",
                "text": { "type": "RichTextPlain", "text": cap }
            });
        }
        block
    }

    fn make_blockquote(text: &str) -> Value {
        json!({
            "type": "RichBlockBlockQuotation",
            "text": { "type": "RichTextPlain", "text": text }
        })
    }

    fn make_table(headers: &[String], rows: &[Vec<String>]) -> Value {
        // هدر
        let header_cells: Vec<Value> = headers
            .iter()
            .map(|h| json!({
                "type": "RichBlockTableCell",
                "is_header": true,
                "text": { "type": "RichTextPlain", "text": h }
            }))
            .collect();

        // ردیف‌ها
        let mut all_rows: Vec<Vec<Value>> = vec![header_cells];
        for row in rows {
            let cells: Vec<Value> = row
                .iter()
                .map(|cell| json!({
                    "type": "RichBlockTableCell",
                    "is_header": false,
                    "text": { "type": "RichTextPlain", "text": cell }
                }))
                .collect();
            all_rows.push(cells);
        }

        json!({
            "type": "RichBlockTable",
            "rows": all_rows
        })
    }

    fn make_divider() -> Value {
        json!({ "type": "RichBlockDivider" })
    }

    fn blocks_to_html(&self, blocks: &[Value]) -> String {
        blocks
            .iter()
            .filter_map(Self::block_to_html)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn block_to_html(block: &Value) -> Option<String> {
        match block["type"].as_str()? {
            "RichBlockParagraph" => {
                Some(format!("<p>{}</p>", Self::rich_text_to_html(&block["text"])))
            }
            "RichBlockSectionHeading" => {
                let level = block["level"].as_u64().unwrap_or(1).clamp(1, 6);
                Some(format!(
                    "<h{level}>{}</h{level}>",
                    Self::rich_text_to_html(&block["text"])
                ))
            }
            "RichBlockBlockQuotation" => {
                Some(format!(
                    "<blockquote>{}</blockquote>",
                    Self::rich_text_to_html(&block["text"])
                ))
            }
            "RichBlockDivider" => Some("<hr/>".to_string()),
            "RichBlockList" => {
                let tag = if block["list_type"].as_str() == Some("ordered") {
                    "ol"
                } else {
                    "ul"
                };
                let items = block["items"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                format!("<li>{}</li>", Self::rich_text_to_html(&item["text"]))
                            })
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                if items.is_empty() {
                    None
                } else {
                    Some(format!("<{tag}>{items}</{tag}>"))
                }
            }
            "RichBlockTable" => {
                let Some(rows) = block["rows"].as_array() else {
                    return None;
                };
                let column_count = rows
                    .iter()
                    .filter_map(Value::as_array)
                    .map(Vec::len)
                    .max()
                    .unwrap_or(0);
                let rows_html = rows
                    .iter()
                    .enumerate()
                    .filter_map(|(row_index, row)| {
                        let cells = row.as_array()?;
                        let cells_html = (0..column_count)
                            .map(|cell_index| {
                                let cell = cells.get(cell_index);
                                let text = cell
                                    .map(|cell| Self::rich_text_to_html(&cell["text"]))
                                    .unwrap_or_default();

                                if row_index == 0 {
                                    format!("<td align=\"right\"><b>{text}</b></td>")
                                } else {
                                    format!("<td align=\"right\">{text}</td>")
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("");
                        Some(format!("<tr>{cells_html}</tr>"))
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if rows_html.is_empty() {
                    None
                } else {
                    Some(format!("<table bordered>{rows_html}</table>"))
                }
            }
            "RichBlockPhoto" => {
                if let Some(url) = block["photo"]["url"].as_str() {
                    let src = Self::escape_html_attr(url);
                    let caption = block
                        .get("caption")
                        .map(|caption| Self::rich_text_to_html(&caption["text"]))
                        .unwrap_or_default();

                    if caption.is_empty() {
                        Some(format!("<img src=\"{src}\"/>"))
                    } else {
                        Some(format!(
                            "<figure><img src=\"{src}\"/><figcaption>{caption}</figcaption></figure>"
                        ))
                    }
                } else {
                    log::warn!("Skipping Telegram file_id photo in rich HTML; it will be sent with sendPhoto");
                    None
                }
            }
            unsupported => {
                log::warn!("Skipping unsupported rich block for HTML send: {}", unsupported);
                None
            }
        }
    }

    fn rich_text_to_html(text: &Value) -> String {
        if let Some(plain) = text.as_str() {
            return Self::escape_html(plain);
        }

        if let Some(parts) = text.as_array() {
            return parts
                .iter()
                .map(Self::rich_text_to_html)
                .collect::<Vec<_>>()
                .join("");
        }

        let Some(obj) = text.as_object() else {
            return String::new();
        };

        let inner = obj
            .get("text")
            .map(Self::rich_text_to_html)
            .unwrap_or_default();

        match obj.get("type").and_then(Value::as_str) {
            Some("RichTextPlain") => obj
                .get("text")
                .and_then(Value::as_str)
                .map(Self::escape_html)
                .unwrap_or_default(),
            Some("RichTextBold") => format!("<b>{inner}</b>"),
            Some("RichTextItalic") => format!("<i>{inner}</i>"),
            Some("RichTextUnderline") => format!("<u>{inner}</u>"),
            Some("RichTextStrikethrough") => format!("<s>{inner}</s>"),
            Some("RichTextCode") => format!("<code>{inner}</code>"),
            Some("RichTextSpoiler") => format!("<tg-spoiler>{inner}</tg-spoiler>"),
            _ => inner,
        }
    }

    fn escape_html(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    fn escape_html_attr(text: &str) -> String {
        Self::escape_html(text).replace('\'', "&apos;")
    }

    // ─── Command handlers ────────────────────────────────────────────────────

    async fn handle_message(&mut self, msg: Message) -> anyhow::Result<()> {
        let chat_id = msg.chat.id;
        let text = msg.text.clone().unwrap_or_default();
        let trimmed = text.trim();

        // اگه عکس فرستاده
        if let Some(photos) = &msg.photo {
            return self.handle_photo(chat_id, photos.clone()).await;
        }

        // دستورات
        match trimmed {
            "/start" => self.cmd_start(chat_id).await?,
            "/new" => self.cmd_new(chat_id).await?,
            "/send" => self.cmd_send(chat_id).await?,
            "/status" => self.cmd_status(chat_id).await?,
            "/cancel" => self.cmd_cancel(chat_id).await?,
            "/help" => self.cmd_help(chat_id).await?,
            cmd if cmd.starts_with("/text") => self.cmd_text(chat_id, cmd).await?,
            cmd if cmd.starts_with("/bold") => self.cmd_formatted(chat_id, cmd, "bold").await?,
            cmd if cmd.starts_with("/italic") => self.cmd_formatted(chat_id, cmd, "italic").await?,
            cmd if cmd.starts_with("/code") => self.cmd_formatted(chat_id, cmd, "code").await?,
            cmd if cmd.starts_with("/spoiler") => self.cmd_formatted(chat_id, cmd, "spoiler").await?,
            cmd if cmd.starts_with("/heading") => self.cmd_heading(chat_id, cmd).await?,
            cmd if cmd.starts_with("/image") => self.cmd_image(chat_id, cmd).await?,
            "/table" => self.cmd_table_start(chat_id).await?,
            "/list" => self.cmd_list_start(chat_id).await?,
            "/olist" => self.cmd_olist_start(chat_id).await?,
            "/quote" => self.cmd_quote_start(chat_id).await?,
            "/divider" => self.cmd_divider(chat_id).await?,
            _ => self.handle_freetext(chat_id, trimmed).await?,
        }
        Ok(())
    }

    async fn cmd_start(&mut self, chat_id: i64) -> anyhow::Result<()> {
        let msg = "👋 <b>ربات Rich Message Builder</b>\n\n\
            با این ربات می‌تونی یه پیام غنی (Rich Message) بسازی و بفرستی.\n\n\
            /new — شروع پیام جدید\n\
            /help — راهنمای کامل دستورات";
        self.send_message(chat_id, msg).await
    }

    async fn cmd_help(&mut self, chat_id: i64) -> anyhow::Result<()> {
        let msg = "📖 <b>راهنمای دستورات</b>\n\n\
            <b>مدیریت:</b>\n\
            /new — شروع پیام جدید\n\
            /send — ارسال پیام نهایی\n\
            /status — نمایش بلاک‌های اضافه‌شده\n\
            /cancel — لغو و پاک کردن\n\n\
            <b>بلاک‌های متنی:</b>\n\
            /text [متن] — پاراگراف ساده\n\
            /bold [متن] — متن ضخیم\n\
            /italic [متن] — متن ایتالیک\n\
            /code [متن] — کد\n\
            /spoiler [متن] — اسپویلر\n\
            /heading [سطح] [متن] — تیتر (سطح: 1-6)\n\n\
            <b>عکس داخل Rich Message:</b>\n\
            /image [URL] [کپشن اختیاری] — عکس با لینک عمومی وسط پیام\n\
            مثال: /image https://example.com/photo.jpg کپشن عکس\n\n\
            <b>بلاک‌های ساختاری:</b>\n\
            /table — جدول (گام‌به‌گام)\n\
            /list — لیست نامرتب\n\
            /olist — لیست مرتب (شماره‌دار)\n\
            /quote — بلاک‌کوت\n\
            /divider — خط جداکننده\n\n\
            <b>عکس:</b>\n\
            عکس تلگرام را اگر مستقیم بفرستی، جدا ارسال می‌شه. برای عکس وسط متن از /image با URL عمومی استفاده کن.";
        self.send_message(chat_id, msg).await
    }

    async fn cmd_new(&mut self, chat_id: i64) -> anyhow::Result<()> {
        self.sessions.insert(chat_id, Session::default());
        self.send_message(chat_id, "✅ پیام جدید شروع شد!\n\nحالا بلاک اضافه کن. /help برای راهنما.").await
    }

    async fn cmd_cancel(&mut self, chat_id: i64) -> anyhow::Result<()> {
        self.sessions.remove(&chat_id);
        self.send_message(chat_id, "❌ لغو شد. پیام پاک شد.").await
    }

    async fn cmd_status(&mut self, chat_id: i64) -> anyhow::Result<()> {
        let session = self.sessions.get(&chat_id);
        match session {
            None => self.send_message(chat_id, "⚠️ پیامی در جریان نیست. /new بزن.").await?,
            Some(s) => {
                let count = s.blocks.len();
                if count == 0 {
                    self.send_message(chat_id, "📭 هنوز بلاکی اضافه نشده.").await?;
                } else {
                    let types: Vec<String> = s.blocks.iter().enumerate().map(|(i, b)| {
                        let t = b["type"].as_str().unwrap_or("?");
                        let label = match t {
                            "RichBlockParagraph" => "📝 پاراگراف",
                            "RichBlockSectionHeading" => "📌 تیتر",
                            "RichBlockPhoto" => "🖼 عکس",
                            "RichBlockTable" => "📊 جدول",
                            "RichBlockList" => "📋 لیست",
                            "RichBlockBlockQuotation" => "💬 بلاک‌کوت",
                            "RichBlockDivider" => "➖ جداکننده",
                            _ => t,
                        };
                        format!("{}. {}", i + 1, label)
                    }).collect();
                    let msg = format!("📦 <b>{} بلاک:</b>\n{}", count, types.join("\n"));
                    self.send_message(chat_id, &msg).await?;
                }
            }
        }
        Ok(())
    }

    async fn cmd_send(&mut self, chat_id: i64) -> anyhow::Result<()> {
        let session = self.sessions.remove(&chat_id);
        match session {
            None => self.send_message(chat_id, "⚠️ پیامی در جریان نیست. /new بزن.").await?,
            Some(s) if s.blocks.is_empty() => {
                self.sessions.insert(chat_id, s);
                self.send_message(chat_id, "⚠️ هیچ بلاکی اضافه نشده!").await?;
            }
            Some(s) => {
                self.send_message(chat_id, "⏳ در حال ارسال...").await?;
                let html = self.blocks_to_html(&s.blocks);
                let has_photos = s
                    .blocks
                    .iter()
                    .any(Self::is_telegram_file_photo);

                if !html.trim().is_empty() {
                    if let Err(e) = self.send_rich_message(chat_id, &s.blocks).await {
                        log::error!("send rich message error: {}", e);
                        self.send_message(chat_id, "❌ ارسال متن Rich Message ناموفق بود. لاگ برنامه رو چک کن.").await?;
                        return Ok(());
                    }
                }

                if has_photos {
                    if let Err(e) = self.send_photo_blocks(chat_id, &s.blocks).await {
                        log::error!("send photo blocks error: {}", e);
                        self.send_message(chat_id, "❌ ارسال عکس ناموفق بود. لاگ برنامه رو چک کن.").await?;
                        return Ok(());
                    }
                }

                if html.trim().is_empty() && !has_photos {
                    self.send_message(chat_id, "⚠️ محتوای قابل ارسال پیدا نشد.").await?;
                } else if html.trim().is_empty() {
                    self.send_message(chat_id, "✅ عکس ارسال شد!").await?;
                } else if has_photos {
                    self.send_message(chat_id, "✅ متن Rich Message و عکس ارسال شدند!").await?;
                } else {
                    self.send_message(chat_id, "✅ پیام Rich Message ارسال شد!").await?;
                }
            }
        }
        Ok(())
    }

    async fn cmd_text(&mut self, chat_id: i64, cmd: &str) -> anyhow::Result<()> {
        let text = cmd.trim_start_matches("/text").trim();
        if text.is_empty() {
            return self.send_message(chat_id, "⚠️ متن رو بعد از /text بنویس.\nمثال: /text سلام دنیا").await;
        }
        self.add_block(chat_id, Self::make_paragraph(text, None)).await
    }

    async fn cmd_formatted(&mut self, chat_id: i64, cmd: &str, format: &str) -> anyhow::Result<()> {
        let prefix = format!("/{}", format);
        let text = cmd.trim_start_matches(prefix.as_str()).trim();
        if text.is_empty() {
            return self.send_message(chat_id, &format!("⚠️ متن رو بعد از /{} بنویس.", format)).await;
        }
        self.add_block(chat_id, Self::make_paragraph(text, Some(format))).await
    }

    async fn cmd_heading(&mut self, chat_id: i64, cmd: &str) -> anyhow::Result<()> {
        // /heading 2 عنوان مقاله
        let rest = cmd.trim_start_matches("/heading").trim();
        let mut parts = rest.splitn(2, ' ');
        let level_str = parts.next().unwrap_or("1");
        let text = parts.next().unwrap_or("").trim();

        let level: u8 = level_str.parse().unwrap_or(1).min(6).max(1);

        if text.is_empty() {
            return self.send_message(chat_id, "⚠️ مثال: /heading 1 عنوان اصلی").await;
        }
        self.add_block(chat_id, Self::make_heading(text, level)).await
    }

    async fn cmd_image(&mut self, chat_id: i64, cmd: &str) -> anyhow::Result<()> {
        let rest = cmd.trim_start_matches("/image").trim();
        let mut parts = rest.splitn(2, char::is_whitespace);
        let url = parts.next().unwrap_or("").trim();
        let caption = parts.next().map(str::trim).filter(|caption| !caption.is_empty());

        if !Self::is_public_media_url(url) {
            return self
                .send_message(
                    chat_id,
                    "⚠️ برای عکس وسط متن باید URL عمومی با http یا https بدی.\nمثال: /image https://example.com/photo.jpg کپشن",
                )
                .await;
        }

        self.add_block(chat_id, Self::make_photo_url(url, caption)).await
    }

    async fn cmd_divider(&mut self, chat_id: i64) -> anyhow::Result<()> {
        self.add_block(chat_id, Self::make_divider()).await
    }

    // جدول - گام اول: درخواست هدر
    async fn cmd_table_start(&mut self, chat_id: i64) -> anyhow::Result<()> {
        if !self.ensure_session(chat_id) {
            return self.send_message(chat_id, "⚠️ اول /new بزن.").await;
        }
        let session = self.sessions.get_mut(&chat_id).unwrap();
        session.waiting_for = Some(WaitingFor::TableHeader);
        self.send_message(
            chat_id,
            "📊 <b>ساخت جدول</b>\n\nهدر ستون‌ها رو با Tab یا | جدا کن:\nمثال: <code>نام\tسن\tشهر</code>",
        ).await
    }

    // لیست - شروع
    async fn cmd_list_start(&mut self, chat_id: i64) -> anyhow::Result<()> {
        if !self.ensure_session(chat_id) {
            return self.send_message(chat_id, "⚠️ اول /new بزن.").await;
        }
        let session = self.sessions.get_mut(&chat_id).unwrap();
        session.waiting_for = Some(WaitingFor::ListItems { ordered: false });
        self.send_message(
            chat_id,
            "📋 <b>لیست نامرتب</b>\n\nهر آیتم رو در یه خط بنویس، سپس /done بزن:",
        ).await
    }

    async fn cmd_olist_start(&mut self, chat_id: i64) -> anyhow::Result<()> {
        if !self.ensure_session(chat_id) {
            return self.send_message(chat_id, "⚠️ اول /new بزن.").await;
        }
        let session = self.sessions.get_mut(&chat_id).unwrap();
        session.waiting_for = Some(WaitingFor::ListItems { ordered: true });
        self.send_message(
            chat_id,
            "🔢 <b>لیست مرتب (شماره‌دار)</b>\n\nهر آیتم رو در یه خط بنویس، سپس /done بزن:",
        ).await
    }

    async fn cmd_quote_start(&mut self, chat_id: i64) -> anyhow::Result<()> {
        if !self.ensure_session(chat_id) {
            return self.send_message(chat_id, "⚠️ اول /new بزن.").await;
        }
        let session = self.sessions.get_mut(&chat_id).unwrap();
        session.waiting_for = Some(WaitingFor::BlockquoteText);
        self.send_message(chat_id, "💬 متن بلاک‌کوت رو بفرست:").await
    }

    // هندل عکس
    async fn handle_photo(&mut self, chat_id: i64, photos: Vec<PhotoSize>) -> anyhow::Result<()> {
        // بزرگ‌ترین عکس رو انتخاب می‌کنیم
        let best = photos.iter().max_by_key(|p| p.width * p.height).unwrap();
        let block = Self::make_photo(&best.file_id, None);
        self.add_block(chat_id, block).await
    }

    // متن آزاد - برای وقتی که state داریم (جدول، لیست، ...)
    async fn handle_freetext(&mut self, chat_id: i64, text: &str) -> anyhow::Result<()> {
        if text == "/done" {
            return self.handle_done(chat_id).await;
        }

        let waiting = self
            .sessions
            .get(&chat_id)
            .and_then(|s| s.waiting_for.as_ref())
            .map(|w| w.clone());

        match waiting {
            None => {
                // اگه session نداره، راهنما بده
                if self.sessions.contains_key(&chat_id) {
                    self.send_message(chat_id, "❓ از دستورات استفاده کن. /help برای راهنما.").await?;
                } else {
                    self.send_message(chat_id, "❓ /new بزن تا شروع کنیم. /help برای راهنما.").await?;
                }
            }

            Some(WaitingFor::TableHeader) => {
                let headers = Self::parse_row(text);
                if headers.is_empty() {
                    self.send_message(chat_id, "⚠️ هدر نامعتبر. دوباره امتحان کن.").await?;
                } else {
                    let session = self.sessions.get_mut(&chat_id).unwrap();
                    session.waiting_for = Some(WaitingFor::TableHeaderData(headers));
                    self.send_message(
                        chat_id,
                        "✅ هدر ثبت شد!\n\nحالا ردیف‌ها رو یکی‌یکی بفرست (هر خط یه ردیف با Tab یا |).\nوقتی تموم شد /done بزن:",
                    ).await?;
                }
            }

            Some(WaitingFor::TableHeaderData(headers)) => {
                // اضافه کردن ردیف به یه buffer موقت
                // برای سادگی، ردیف‌ها رو به‌صورت جداگانه در waiting_for نگه می‌داریم
                // راه‌حل: جدول رو فقط با header می‌سازیم و هر ردیف رو به blocks اضافه می‌کنیم
                // ولی چون باید همه با هم باشن، از یه رویکرد دیگه استفاده می‌کنیم:
                // آخرین بلاک جدول رو پیدا می‌کنیم و ردیف اضافه می‌کنیم

                let row = Self::parse_row(text);
                let session = self.sessions.get_mut(&chat_id).unwrap();

                // اگه بلاک جدول موجود نداریم، بسازیم
                let has_table = session.blocks.last()
                    .map(|b| b["type"] == "RichBlockTable")
                    .unwrap_or(false);

                if !has_table {
                    // جدول جدید با فقط هدر
                    let table = Self::make_table(&headers, &[]);
                    session.blocks.push(table);
                }

                // ردیف جدید به آخرین جدول اضافه کن
                if let Some(table) = session.blocks.last_mut() {
                    if let Some(rows) = table["rows"].as_array_mut() {
                        let cells: Vec<Value> = row.iter().map(|c| json!({
                            "type": "RichBlockTableCell",
                            "is_header": false,
                            "text": { "type": "RichTextPlain", "text": c }
                        })).collect();
                        rows.push(json!(cells));
                    }
                }
                session.waiting_for = Some(WaitingFor::TableHeaderData(headers));
                self.send_message(chat_id, "✅ ردیف اضافه شد. ادامه بده یا /done بزن.").await?;
            }

            Some(WaitingFor::ListItems { ordered }) => {
                let session = self.sessions.get_mut(&chat_id).unwrap();
                let has_list = session.blocks.last()
                    .map(|b| b["type"] == "RichBlockList")
                    .unwrap_or(false);

                if !has_list {
                    let new_list = json!({
                        "type": "RichBlockList",
                        "list_type": if ordered { "ordered" } else { "unordered" },
                        "items": []
                    });
                    session.blocks.push(new_list);
                }

                if let Some(list) = session.blocks.last_mut() {
                    if let Some(items) = list["items"].as_array_mut() {
                        items.push(json!({
                            "type": "RichBlockListItem",
                            "text": { "type": "RichTextPlain", "text": text }
                        }));
                    }
                }
                self.send_message(chat_id, "✅ آیتم اضافه شد. ادامه بده یا /done بزن.").await?;
            }

            Some(WaitingFor::BlockquoteText) => {
                let block = Self::make_blockquote(text);
                let session = self.sessions.get_mut(&chat_id).unwrap();
                session.waiting_for = None;
                session.blocks.push(block);
                self.send_message(chat_id, "✅ بلاک‌کوت اضافه شد!").await?;
            }
        }

        Ok(())
    }

    async fn handle_done(&mut self, chat_id: i64) -> anyhow::Result<()> {
        if let Some(session) = self.sessions.get_mut(&chat_id) {
            session.waiting_for = None;
            self.send_message(chat_id, "✅ بلاک کامل شد! می‌تونی بلاک بعدی رو اضافه کنی یا /send بزنی.").await?;
        }
        Ok(())
    }

    // ─── Helpers ──────────────────────────────────────────────────────────────

    fn ensure_session(&mut self, chat_id: i64) -> bool {
        if !self.sessions.contains_key(&chat_id) {
            self.sessions.insert(chat_id, Session::default());
        }
        true
    }

    async fn add_block(&mut self, chat_id: i64, block: Value) -> anyhow::Result<()> {
        self.ensure_session(chat_id);
        let session = self.sessions.get_mut(&chat_id).unwrap();
        session.waiting_for = None; // clear any pending state
        let block_type = block["type"].as_str().unwrap_or("?").to_string();
        session.blocks.push(block);
        let count = session.blocks.len();
        self.send_message(
            chat_id,
            &format!("✅ بلاک «{}» اضافه شد (مجموع: {}).", block_type, count),
        ).await
    }

    fn parse_row(text: &str) -> Vec<String> {
        // پشتیبانی از Tab و |
        if text.contains('\t') {
            text.split('\t').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
        } else if text.contains('|') {
            text.split('|').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
        } else {
            vec![text.trim().to_string()]
        }
    }

    fn is_public_media_url(url: &str) -> bool {
        url.starts_with("https://") || url.starts_with("http://")
    }

    fn is_telegram_file_photo(block: &Value) -> bool {
        block["type"].as_str() == Some("RichBlockPhoto") && block["photo"]["file_id"].is_string()
    }

    // ─── Main loop ────────────────────────────────────────────────────────────

    async fn run(&mut self) -> anyhow::Result<()> {
        log::info!("Bot started!");
        let mut offset: i64 = 0;

        loop {
            match self.get_updates(offset).await {
                Err(e) => {
                    log::error!("getUpdates error: {}", e);
                    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                }
                Ok(updates) => {
                    for update in updates {
                        offset = update.update_id + 1;
                        if let Some(msg) = update.message {
                            if let Err(e) = self.handle_message(msg).await {
                                log::error!("handle_message error: {}", e);
                            }
                        }
                    }
                }
            }
        }
    }
}

// ─── Entry point ──────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::init();
    dotenv::dotenv().ok();

    let token = env::var("TELEGRAM_BOT_TOKEN")
        .expect("TELEGRAM_BOT_TOKEN not set in environment / .env");

    let mut bot = Bot::new(token);
    bot.run().await
}
