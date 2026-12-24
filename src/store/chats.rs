use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Store;
use crate::chats::{
    MAX_ASSISTANT_BYTES, MAX_CHATS, MAX_CHAT_ERROR_BYTES, MAX_CHAT_MESSAGES, MAX_CHAT_TEXT_BYTES,
    MAX_USER_BYTES,
};
use crate::error::{identifier, require};
use crate::model::{default_zoom_percent, stored_zoom, validate_zoom};
use crate::{
    derive_chat_title, render_chat_prompt, validate_model_identifier, AgentAction, ChatAppearance,
    ChatMessage, ChatMessageStatus, ChatRole, ChatSummary, ChatThread, CoreError, Result,
    SelectionSnapshot,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatPreferences {
    appearance: ChatAppearance,
    zoom_percent: u32,
    model: Option<String>,
    #[serde(default)]
    model_override: bool,
    #[serde(default)]
    model_revision: u32,
}

impl Store {
    /// Creates an independent chat with immutable action/selection copies and no messages.
    /// At 100 chats, creation fails without deleting existing chats.
    pub fn create_chat(
        &self,
        snapshot: &SelectionSnapshot,
        action: &AgentAction,
    ) -> Result<ChatThread> {
        self.create_chat_with_model(snapshot, action, action.model.as_deref())
    }

    /// Freezes an explicit or reliably offline-resolved command model at creation.
    /// `None` records an unresolved Codex default, not a verified provider model.
    /// The original action's explicit model cannot be replaced by a different value.
    pub fn create_chat_with_model(
        &self,
        snapshot: &SelectionSnapshot,
        action: &AgentAction,
        model: Option<&str>,
    ) -> Result<ChatThread> {
        let now = Utc::now();
        let timestamp = now.to_rfc3339();
        let chat = ChatThread {
            id: Uuid::new_v4().to_string(),
            title: derive_chat_title(&action.title, &snapshot.text),
            created_at: timestamp.clone(),
            updated_at: timestamp,
            snapshot: snapshot.clone(),
            action: action.clone(),
            model: model.map(str::to_owned),
            model_override: false,
            model_revision: 0,
            appearance: ChatAppearance::default(),
            zoom_percent: default_zoom_percent(),
            messages: Vec::new(),
        };
        chat.validate()?;
        let transaction = self.connection.unchecked_transaction()?;
        let count: usize =
            transaction.query_row("SELECT COUNT(*) FROM chats", [], |row| row.get(0))?;
        require(
            count < MAX_CHATS,
            "chat limit is 100; delete a chat before creating another",
        )?;
        transaction.execute(
            "INSERT INTO chats(id,title,created_at,updated_at,updated_ms,snapshot_json,action_json) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![chat.id, chat.title, chat.created_at, chat.updated_at, now.timestamp_millis(), serde_json::to_string(snapshot)?, serde_json::to_string(action)?],
        )?;
        let preferences = ChatPreferences {
            appearance: chat.appearance,
            zoom_percent: chat.zoom_percent,
            model: chat.model.clone(),
            model_override: chat.model_override,
            model_revision: chat.model_revision,
        };
        transaction.execute(
            "INSERT INTO chat_preferences(chat_id,payload) VALUES(?1,?2)",
            params![chat.id, serde_json::to_string(&preferences)?],
        )?;
        transaction.commit()?;
        Ok(chat)
    }

    /// Lists independent chat summaries, most recently updated first.
    pub fn list_chats(&self) -> Result<Vec<ChatSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT chats.id,chats.title,chats.created_at,chats.updated_at,
             (SELECT COUNT(*) FROM chat_messages WHERE chat_id=chats.id),
             EXISTS(SELECT 1 FROM chat_messages WHERE chat_id=chats.id AND role='assistant' AND status IN ('pending','running')),
             chats.action_json, chat_preferences.payload
             FROM chats LEFT JOIN chat_preferences ON chat_preferences.chat_id=chats.id ORDER BY chats.updated_ms DESC,chats.rowid DESC LIMIT 100",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, usize>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut summaries = Vec::new();
        for row in rows {
            let (
                id,
                title,
                created_at,
                updated_at,
                message_count,
                busy,
                action_json,
                preferences_json,
            ) = row?;
            let action: AgentAction = serde_json::from_str(&action_json)?;
            action.validate()?;
            let preferences = load_preferences(preferences_json.as_deref(), &action)?;
            summaries.push(ChatSummary {
                id,
                title,
                created_at,
                updated_at,
                message_count,
                busy,
                action_title: action.title,
                model: preferences.model,
                model_revision: preferences.model_revision,
            });
        }
        Ok(summaries)
    }

    /// Changes only this chat's typography, preserving model, messages and its scale.
    pub fn set_chat_appearance(&self, id: &str, appearance: &ChatAppearance) -> Result<ChatThread> {
        appearance.validate()?;
        self.update_chat_preference(id, "appearance", serde_json::to_value(appearance)?)
    }

    /// Changes only this chat window's scale, independently from other windows.
    pub fn set_chat_zoom(&self, id: &str, percent: u32) -> Result<ChatThread> {
        validate_zoom(percent)?;
        self.update_chat_preference(id, "zoomPercent", serde_json::to_value(percent)?)
    }

    /// Changes the next request's model for this chat, preserving its frozen input and history.
    /// `None` intentionally clears the explicit model; it never falls back to the action model.
    /// Pending and running requests reject changes, including calls that bypass the UI.
    pub fn set_chat_model(&self, id: &str, model: Option<&str>) -> Result<ChatThread> {
        if let Some(model) = model {
            validate_model_identifier(model)?;
        }
        self.update_chat_preference(id, "model", serde_json::to_value(model)?)
    }

    fn update_chat_preference(
        &self,
        id: &str,
        field: &str,
        setting: serde_json::Value,
    ) -> Result<ChatThread> {
        identifier(id, "chat id")?;
        let transaction = self.connection.unchecked_transaction()?;
        let mut chat = load_chat(&transaction, id)?
            .ok_or_else(|| CoreError::Validation("chat does not exist".to_owned()))?;
        if field == "model" {
            require(
                !chat.messages.iter().any(|message| {
                    message.role == ChatRole::Assistant && !message.status.is_terminal()
                }),
                "cannot change the chat model while a request is active",
            )?;
        }
        let raw: Option<String> = transaction
            .query_row(
                "SELECT payload FROM chat_preferences WHERE chat_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let mut value = match raw {
            Some(raw) => serde_json::from_str::<serde_json::Value>(&raw)?,
            None => serde_json::to_value(ChatPreferences {
                appearance: chat.appearance,
                zoom_percent: chat.zoom_percent,
                model: chat.model.clone(),
                model_override: chat.model_override,
                model_revision: chat.model_revision,
            })?,
        };
        let fields = value.as_object_mut().ok_or_else(|| {
            CoreError::Validation("chat preferences must be an object".to_owned())
        })?;
        fields.insert(field.to_owned(), setting);
        if field == "model" {
            fields.insert("modelOverride".to_owned(), serde_json::Value::Bool(true));
            let revision = chat.model_revision.checked_add(1).ok_or_else(|| {
                CoreError::Validation("chat model revision limit reached".to_owned())
            })?;
            fields.insert("modelRevision".to_owned(), serde_json::to_value(revision)?);
        }
        let preferences = load_preferences(Some(&serde_json::to_string(&value)?), &chat.action)?;
        chat.appearance = preferences.appearance;
        chat.zoom_percent = preferences.zoom_percent;
        chat.model = preferences.model;
        chat.model_override = preferences.model_override;
        chat.model_revision = preferences.model_revision;
        chat.validate()?;
        transaction.execute("INSERT INTO chat_preferences(chat_id,payload) VALUES(?1,?2) ON CONFLICT(chat_id) DO UPDATE SET payload=excluded.payload", params![id, serde_json::to_string(&value)?])?;
        transaction.commit()?;
        Ok(chat)
    }

    pub(super) fn migrate_chat_preferences(&self) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        let mut statement = transaction
            .prepare("SELECT id,title,action_json,snapshot_json FROM chats LIMIT 101")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let rows = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        require(rows.len() <= MAX_CHATS, "stored chat count exceeds 100")?;
        drop(statement);
        for (id, title, action_json, snapshot_json) in rows {
            let action: AgentAction = serde_json::from_str(&action_json)?;
            let snapshot: SelectionSnapshot = serde_json::from_str(&snapshot_json)?;
            action.validate()?;
            snapshot.validate()?;
            let preferences = ChatPreferences {
                appearance: ChatAppearance::default(),
                zoom_percent: default_zoom_percent(),
                model: action.model.clone(),
                model_override: false,
                model_revision: 0,
            };
            transaction.execute(
                "INSERT OR IGNORE INTO chat_preferences(chat_id,payload) VALUES(?1,?2)",
                params![id, serde_json::to_string(&preferences)?],
            )?;
            if title == action.title {
                let title = derive_chat_title(&action.title, &snapshot.text);
                transaction.execute("UPDATE chats SET title=?1 WHERE id=?2", params![title, id])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Loads the complete immutable chat seed and ordered persisted messages.
    pub fn get_chat(&self, id: &str) -> Result<Option<ChatThread>> {
        identifier(id, "chat id")?;
        load_chat(&self.connection, id)
    }

    /// Deletes one chat and its messages atomically, preserving other chats and sources.
    pub fn delete_chat(&self, id: &str) -> Result<bool> {
        identifier(id, "chat id")?;
        Ok(self
            .connection
            .execute("DELETE FROM chats WHERE id=?1", [id])?
            > 0)
    }

    /// Atomically adds the exact user question and one pending assistant with stable IDs.
    /// Rejects busy chats, reused request IDs, excessive text/history, and oversized prompts.
    pub fn begin_turn(
        &self,
        chat_id: &str,
        request_id: &str,
        user_text: &str,
    ) -> Result<ChatThread> {
        self.begin_turn_with_images(chat_id, request_id, user_text, &[])
    }

    /// Fetch only the selected turn's attachments for an explicit repeat.
    pub fn chat_images(&self, chat_id: &str, request_id: &str) -> Result<Vec<Vec<u8>>> {
        let mut query = self.connection.prepare(
            "SELECT i.data FROM chat_images i JOIN chat_messages m ON i.message_id=m.id
             WHERE m.chat_id=?1 AND m.request_id=?2 ORDER BY i.position",
        )?;
        let rows = query.query_map(params![chat_id, request_id], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Persist images and their question in the same transaction.
    pub fn begin_turn_with_images(
        &self,
        chat_id: &str,
        request_id: &str,
        user_text: &str,
        images: &[Vec<u8>],
    ) -> Result<ChatThread> {
        require(
            images.len() <= 4 && images.iter().map(Vec::len).sum::<usize>() <= 10 * 1024 * 1024,
            "chat image limit exceeded",
        )?;
        identifier(chat_id, "chat id")?;
        identifier(request_id, "request id")?;
        require(
            !user_text.trim().is_empty() && user_text.len() <= MAX_USER_BYTES,
            "user question must contain 1..16384 bytes",
        )?;
        let transaction = self.connection.unchecked_transaction()?;
        let mut chat = load_chat(&transaction, chat_id)?
            .ok_or_else(|| CoreError::Validation("chat does not exist".to_owned()))?;
        require(
            !chat.messages.iter().any(|message| {
                message.role == ChatRole::Assistant && !message.status.is_terminal()
            }),
            "chat already has an active request",
        )?;
        require(
            !chat
                .messages
                .iter()
                .any(|message| message.request_id == request_id),
            "chat request ID has already been used",
        )?;
        require(
            chat.messages.len().saturating_add(2) <= MAX_CHAT_MESSAGES,
            "chat limit is 100 messages",
        )?;
        let now = Utc::now();
        let timestamp = now.to_rfc3339();
        let user = ChatMessage {
            id: Uuid::new_v4().to_string(),
            chat_id: chat_id.to_owned(),
            role: ChatRole::User,
            text: user_text.to_owned(),
            image_count: images.len(),
            status: ChatMessageStatus::Completed,
            request_id: request_id.to_owned(),
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
            error: None,
        };
        let assistant = ChatMessage {
            id: Uuid::new_v4().to_string(),
            chat_id: chat_id.to_owned(),
            role: ChatRole::Assistant,
            image_count: 0,
            text: String::new(),
            status: ChatMessageStatus::Pending,
            request_id: request_id.to_owned(),
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
            error: None,
        };
        let user_id = user.id.clone();
        chat.messages.push(user);
        chat.messages.push(assistant);
        chat.updated_at = timestamp;
        chat.validate()?;
        render_chat_prompt(&chat, request_id)?;
        for message in &chat.messages[chat.messages.len() - 2..] {
            insert_message(&transaction, message)?;
        }
        for (position, data) in images.iter().enumerate() {
            transaction.execute(
                "INSERT INTO chat_images(message_id,position,data) VALUES(?1,?2,?3)",
                params![user_id, position, data],
            )?;
        }
        update_chat_time(
            &transaction,
            chat_id,
            &chat.updated_at,
            now.timestamp_millis(),
        )?;
        transaction.commit()?;
        Ok(chat)
    }

    /// Marks the matching active assistant as running; late/deleted requests return `None`.
    pub fn mark_chat_running(
        &self,
        chat_id: &str,
        request_id: &str,
    ) -> Result<Option<ChatMessage>> {
        self.mutate_chat_assistant(chat_id, request_id, ChatMessageStatus::Running, "", None)
    }

    /// Appends one bounded text delta to the matching active assistant.
    /// A first delta also changes pending to running. Terminal/late events return `None`.
    pub fn append_chat_delta(
        &self,
        chat_id: &str,
        request_id: &str,
        delta: &str,
    ) -> Result<Option<ChatMessage>> {
        self.mutate_chat_assistant(chat_id, request_id, ChatMessageStatus::Running, delta, None)
    }

    /// Closes the matching request once, retaining partial text and optional error details.
    /// Only terminal statuses are accepted; duplicate and late terminals return `None`.
    pub fn finish_chat_turn(
        &self,
        chat_id: &str,
        request_id: &str,
        status: ChatMessageStatus,
        error: Option<&str>,
    ) -> Result<Option<ChatMessage>> {
        require(
            status.is_terminal(),
            "finish_chat_turn requires a terminal status",
        )?;
        self.mutate_chat_assistant(chat_id, request_id, status, "", error)
    }

    /// Recovers unfinished requests after process startup or controlled interruption.
    /// User messages and accumulated assistant text are retained. Called automatically on open.
    pub fn recover_chat_turns(&self) -> Result<usize> {
        let now = Utc::now();
        let timestamp = now.to_rfc3339();
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute(
            "UPDATE chats SET updated_at=?1,updated_ms=?2 WHERE id IN
             (SELECT chat_id FROM chat_messages WHERE role='assistant' AND status IN ('pending','running'))",
            params![timestamp, now.timestamp_millis()],
        )?;
        let recovered = transaction.execute(
            "UPDATE chat_messages SET status='interrupted',updated_at=?1,error='Application stopped before this request completed.'
             WHERE role='assistant' AND status IN ('pending','running')",
            [timestamp],
        )?;
        transaction.commit()?;
        Ok(recovered)
    }

    fn mutate_chat_assistant(
        &self,
        chat_id: &str,
        request_id: &str,
        status: ChatMessageStatus,
        delta: &str,
        error: Option<&str>,
    ) -> Result<Option<ChatMessage>> {
        identifier(chat_id, "chat id")?;
        identifier(request_id, "request id")?;
        require(
            delta.len() <= MAX_ASSISTANT_BYTES,
            "assistant delta exceeds 256 KiB",
        )?;
        if let Some(error) = error {
            require(
                error.len() <= MAX_CHAT_ERROR_BYTES,
                "chat error exceeds 4 KiB",
            )?;
        }
        let transaction = self.connection.unchecked_transaction()?;
        let message = transaction.query_row(
            "SELECT id,chat_id,role,text,status,request_id,created_at,updated_at,error,(SELECT COUNT(*) FROM chat_images WHERE message_id=chat_messages.id) FROM chat_messages
             WHERE chat_id=?1 AND request_id=?2 AND role='assistant' AND status IN ('pending','running')",
            params![chat_id, request_id], read_message,
        ).optional()?;
        let Some(mut message) = message else {
            return Ok(None);
        };
        message.validate()?;
        require(
            message.text.len().saturating_add(delta.len()) <= MAX_ASSISTANT_BYTES,
            "assistant answer exceeds 256 KiB",
        )?;
        let total: usize = transaction.query_row("SELECT COALESCE(SUM(length(CAST(text AS BLOB))),0) FROM chat_messages WHERE chat_id=?1", [chat_id], |row| row.get(0))?;
        require(
            total.saturating_add(delta.len()) <= MAX_CHAT_TEXT_BYTES,
            "chat text exceeds 2 MiB",
        )?;
        let now = Utc::now();
        message.text.push_str(delta);
        message.status = status;
        message.error = error.map(str::to_owned);
        message.updated_at = now.to_rfc3339();
        transaction.execute(
            "UPDATE chat_messages SET text=?1,status=?2,updated_at=?3,error=?4 WHERE id=?5 AND status IN ('pending','running')",
            params![message.text, status_string(status), message.updated_at, message.error, message.id],
        )?;
        update_chat_time(
            &transaction,
            chat_id,
            &message.updated_at,
            now.timestamp_millis(),
        )?;
        transaction.commit()?;
        Ok(Some(message))
    }
}

fn load_chat(connection: &Connection, id: &str) -> Result<Option<ChatThread>> {
    let row = connection
        .query_row(
            "SELECT title,created_at,updated_at,snapshot_json,action_json FROM chats WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((title, created_at, updated_at, snapshot_json, action_json)) = row else {
        return Ok(None);
    };
    let mut statement = connection.prepare("SELECT id,chat_id,role,text,status,request_id,created_at,updated_at,error,(SELECT COUNT(*) FROM chat_images WHERE message_id=chat_messages.id) FROM chat_messages WHERE chat_id=?1 ORDER BY rowid LIMIT 101")?;
    let messages = statement
        .query_map([id], read_message)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let chat = ChatThread {
        id: id.to_owned(),
        title,
        created_at,
        updated_at,
        snapshot: serde_json::from_str(&snapshot_json)?,
        action: serde_json::from_str(&action_json)?,
        model: None,
        model_override: false,
        model_revision: 0,
        appearance: ChatAppearance::default(),
        zoom_percent: default_zoom_percent(),
        messages,
    };
    let raw: Option<String> = connection
        .query_row(
            "SELECT payload FROM chat_preferences WHERE chat_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let preferences = load_preferences(raw.as_deref(), &chat.action)?;
    let chat = ChatThread {
        model: preferences.model,
        model_override: preferences.model_override,
        model_revision: preferences.model_revision,
        appearance: preferences.appearance,
        zoom_percent: preferences.zoom_percent,
        ..chat
    };
    chat.validate()?;
    Ok(Some(chat))
}

fn load_preferences(raw: Option<&str>, action: &AgentAction) -> Result<ChatPreferences> {
    let value = raw
        .map(serde_json::from_str::<serde_json::Value>)
        .transpose()?;
    let fields = value.as_ref().and_then(serde_json::Value::as_object);
    require(
        value.is_none() || fields.is_some(),
        "chat preferences must be an object",
    )?;
    let model = match fields.and_then(|fields| fields.get("model")) {
        None => action.model.clone(),
        Some(value) => serde_json::from_value::<Option<String>>(value.clone())?,
    };
    if let Some(model) = &model {
        validate_model_identifier(model)?;
    }
    let model_override = fields
        .and_then(|fields| fields.get("modelOverride"))
        .map(|value| serde_json::from_value::<bool>(value.clone()))
        .transpose()?
        .unwrap_or(false);
    let model_revision = fields
        .and_then(|fields| fields.get("modelRevision"))
        .map(|value| serde_json::from_value::<u32>(value.clone()))
        .transpose()?
        .unwrap_or(0);
    if let Some(original) = action.model.as_ref().filter(|_| !model_override) {
        require(
            model.as_ref() == Some(original),
            "chat model must preserve the explicit original action model",
        )?;
    }
    Ok(ChatPreferences {
        appearance: ChatAppearance::from_stored_value(
            fields.and_then(|fields| fields.get("appearance")),
        ),
        zoom_percent: stored_zoom(fields.and_then(|fields| fields.get("zoomPercent"))),
        model,
        model_override,
        model_revision,
    })
}

fn read_message(row: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    let role: String = row.get(2)?;
    let status: String = row.get(4)?;
    let role = match role.as_str() {
        "user" => ChatRole::User,
        "assistant" => ChatRole::Assistant,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let status = match status.as_str() {
        "pending" => ChatMessageStatus::Pending,
        "running" => ChatMessageStatus::Running,
        "completed" => ChatMessageStatus::Completed,
        "cancelled" => ChatMessageStatus::Cancelled,
        "failed" => ChatMessageStatus::Failed,
        "interrupted" => ChatMessageStatus::Interrupted,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(ChatMessage {
        id: row.get(0)?,
        chat_id: row.get(1)?,
        role,
        text: row.get(3)?,
        status,
        request_id: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        error: row.get(8)?,
        image_count: row.get(9)?,
    })
}

fn insert_message(transaction: &Transaction<'_>, message: &ChatMessage) -> Result<()> {
    let role = match message.role {
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
    };
    transaction.execute(
        "INSERT INTO chat_messages(id,chat_id,role,text,status,request_id,created_at,updated_at,error) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![message.id, message.chat_id, role, message.text, status_string(message.status), message.request_id, message.created_at, message.updated_at, message.error],
    )?;
    Ok(())
}

fn update_chat_time(
    transaction: &Transaction<'_>,
    chat_id: &str,
    timestamp: &str,
    millis: i64,
) -> Result<()> {
    transaction.execute(
        "UPDATE chats SET updated_at=?1,updated_ms=?2 WHERE id=?3",
        params![timestamp, millis, chat_id],
    )?;
    Ok(())
}

fn status_string(status: ChatMessageStatus) -> &'static str {
    match status {
        ChatMessageStatus::Pending => "pending",
        ChatMessageStatus::Running => "running",
        ChatMessageStatus::Completed => "completed",
        ChatMessageStatus::Cancelled => "cancelled",
        ChatMessageStatus::Failed => "failed",
        ChatMessageStatus::Interrupted => "interrupted",
    }
}
