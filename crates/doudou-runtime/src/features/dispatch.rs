//! Default [`BrokerHandler`] routing all Douyin chat, video, and diagnostic commands.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use doudou_cdp::{AuthPolicy, ChromeSession, SessionMode};
use doudou_core::{DoudouError, Result};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::broker::server::{BrokerDispatchContext, BrokerHandler};
use crate::features::{auth, auth_transfer, chat, diagnostics, live, video};
use crate::reads::chat::refresh_session_index;

/// Production broker command router matching Python's `features/broker.py::dispatch`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultBrokerHandler;

#[async_trait]
impl BrokerHandler for DefaultBrokerHandler {
    async fn handle(
        &self,
        command: &str,
        params: &Value,
        session: &Arc<AsyncMutex<ChromeSession>>,
        home: &Path,
        data_root: &Path,
        profile_name: &str,
    ) -> Result<Option<Value>> {
        self.handle_with_context(
            command,
            params,
            BrokerDispatchContext {
                session,
                creator_session: None,
                home,
                data_root,
                profile_name,
            },
        )
        .await
    }

    async fn handle_with_context(
        &self,
        command: &str,
        params: &Value,
        ctx: BrokerDispatchContext<'_>,
    ) -> Result<Option<Value>> {
        let BrokerDispatchContext {
            session,
            creator_session,
            home,
            data_root,
            profile_name,
        } = ctx;
        let result = match command {
            "session.auth.start" => {
                auth::auth_start(session, home, data_root, profile_name, params).await?
            }
            "session.auth.status" => {
                auth::auth_status(session, home, data_root, profile_name).await?
            }
            "session.auth.refresh_qr" => {
                auth::auth_refresh_qr(session, home, data_root, profile_name).await?
            }
            "session.auth.sms_send" => {
                auth::auth_sms_send(session, home, data_root, profile_name, params).await?
            }
            "session.auth.sms_verify" => {
                auth::auth_sms_verify(session, home, data_root, profile_name, params).await?
            }
            "session.auth.wait" => {
                auth::auth_wait(session, home, data_root, profile_name, params).await?
            }
            "session.auth.export" => {
                auth_transfer::auth_export(session, home, data_root, profile_name, params).await?
            }
            "session.auth.import" => {
                auth_transfer::auth_import(session, home, data_root, profile_name, params).await?
            }
            "session.refresh" => {
                let is_fake = {
                    let guard = session.lock().await;
                    guard.mode() == SessionMode::Fake
                };
                if is_fake {
                    let mut guard = session.lock().await;
                    let login = guard.ensure_authenticated(AuthPolicy::FailFast).await?;
                    let status = guard.status().await;
                    json!({
                        "status": "ready",
                        "initialization_count": status.context_generation,
                        "page_url": status.page_url,
                        "login": login,
                    })
                } else {
                    let mut guard = session.lock().await;
                    refresh_session_index(&mut guard, home, data_root, profile_name, true).await?
                }
            }
            "conversations.refresh" => {
                let force = params
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let kind = params.get("kind").and_then(Value::as_str).unwrap_or("all");
                let inbox = params.get("inbox").and_then(Value::as_str).unwrap_or("all");
                chat::conversations(session, home, data_root, profile_name, force, kind, inbox)
                    .await?
            }
            "messages.collect" => {
                chat::collect(session, home, data_root, profile_name, params).await?
            }
            "chat.send.preview" => {
                chat::plan_send(session, home, data_root, profile_name, params).await?
            }
            "chat.send.execute" => {
                chat::execute_send(session, home, data_root, profile_name, params).await?
            }
            "chat.send.batch.preview" => {
                chat::plan_batch(session, home, data_root, profile_name, params).await?
            }
            "chat.send.batch.execute" => {
                chat::execute_batch(session, home, data_root, profile_name, params).await?
            }
            "chat.like.preview" => {
                chat::plan_like(session, home, data_root, profile_name, params).await?
            }
            "chat.like.execute" => {
                chat::execute_like(session, home, data_root, profile_name, params).await?
            }
            "chat.message.recall.preview" => {
                chat::plan_recall(session, home, data_root, profile_name, params).await?
            }
            "chat.message.recall.execute" => {
                chat::execute_recall(session, home, data_root, profile_name, params).await?
            }
            "chat.message.delete.preview" => {
                chat::plan_delete_message(session, home, data_root, profile_name, params).await?
            }
            "chat.message.delete.execute" => {
                chat::execute_delete_message(session, home, data_root, profile_name, params).await?
            }
            "chat.conversation.delete.preview" => {
                chat::plan_delete_conversation(session, home, data_root, profile_name, params)
                    .await?
            }
            "chat.conversation.delete.execute" => {
                chat::execute_delete_conversation(session, home, data_root, profile_name, params)
                    .await?
            }
            "chat.conversation.mark_read.preview" => {
                chat::plan_mark_read(session, home, data_root, profile_name, params).await?
            }
            "chat.conversation.mark_read.execute" => {
                chat::execute_mark_read(session, home, data_root, profile_name, params).await?
            }
            "chat.conversation.setting.preview" => {
                chat::plan_conversation_setting(session, home, data_root, profile_name, params)
                    .await?
            }
            "chat.conversation.setting.execute" => {
                chat::execute_conversation_setting(session, home, data_root, profile_name, params)
                    .await?
            }
            "chat.group.create.preview" => {
                chat::plan_group_create(home, data_root, profile_name, params)?
            }
            "chat.group.create.execute" => {
                chat::execute_group_create(session, home, data_root, profile_name, params).await?
            }
            "chat.group.add.preview" => {
                chat::plan_group_add(session, home, data_root, profile_name, params).await?
            }
            "chat.group.add.execute" => {
                chat::execute_group_add(session, home, data_root, profile_name, params).await?
            }
            "chat.group.leave.preview" => {
                chat::plan_group_leave(session, home, data_root, profile_name, params).await?
            }
            "chat.group.leave.execute" => {
                chat::execute_group_leave(session, home, data_root, profile_name, params).await?
            }
            "chat.message.audio_text" => {
                chat::audio_text(session, home, data_root, profile_name, params).await?
            }
            "chat.conversation.read_index" => {
                chat::read_index(session, home, data_root, profile_name, params).await?
            }
            "chat.conversation.core_info" => {
                chat::core_info(session, home, data_root, profile_name, params).await?
            }
            "chat.watch" => {
                chat::watch_with_context(
                    session,
                    None,
                    Some((home, data_root, profile_name)),
                    params,
                )
                .await?
            }
            "live.status" => live::status(session, home, data_root, profile_name, params).await?,
            "live.watch" => {
                live::watch_with_context(
                    session,
                    None,
                    Some((home, data_root, profile_name)),
                    params,
                )
                .await?
            }
            "identity.resolve" => {
                let douyin_id = params
                    .get("douyin_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing douyin_id."))?;
                video::identity(session, home, data_root, profile_name, douyin_id).await?
            }
            "videos.collect" => {
                video::videos(session, home, data_root, profile_name, params).await?
            }
            "video.collect" => video::video(session, home, data_root, profile_name, params).await?,
            "video.publish.preview" => video::plan_publish(
                home,
                data_root,
                profile_name,
                params.get("payload").unwrap_or(params),
            )?,
            "video.publish.execute" => {
                video::execute_publish(session, home, data_root, profile_name, params).await?
            }
            "video.delete.preview" => video::plan_delete_work(
                home,
                data_root,
                profile_name,
                params.get("payload").unwrap_or(params),
            )?,
            "video.delete.execute" => {
                video::execute_delete_work(session, home, data_root, profile_name, params).await?
            }
            "video.works.list" => {
                video::list_creator_works(session, home, data_root, profile_name, params).await?
            }
            "video.mixes.list" => {
                video::list_creator_mixes(session, home, data_root, profile_name, params).await?
            }
            "video.mix.detail" => {
                video::get_creator_mix_detail(session, home, data_root, profile_name, params)
                    .await?
            }
            "video.mix.items" => {
                video::list_creator_mix_items(session, home, data_root, profile_name, params)
                    .await?
            }
            "video.mix.create.preview" => {
                video::plan_mix_create(session, home, data_root, profile_name, params).await?
            }
            "video.mix.create.execute" => {
                video::execute_mix_create(session, home, data_root, profile_name, params).await?
            }
            "video.mix.update.preview" => {
                video::plan_mix_update(session, home, data_root, profile_name, params).await?
            }
            "video.mix.update.execute" => {
                video::execute_mix_update(session, home, data_root, profile_name, params).await?
            }
            "video.mix.items.edit.preview" => {
                video::plan_mix_edit_items(session, home, data_root, profile_name, params).await?
            }
            "video.mix.items.edit.execute" => {
                video::execute_mix_edit_items(session, home, data_root, profile_name, params)
                    .await?
            }
            "video.mix.reorder.preview" => {
                video::plan_mix_reorder(session, home, data_root, profile_name, params).await?
            }
            "video.mix.reorder.execute" => {
                video::execute_mix_reorder(session, home, data_root, profile_name, params).await?
            }
            "video.mix.delete.preview" => {
                video::plan_mix_delete(session, home, data_root, profile_name, params).await?
            }
            "video.mix.delete.execute" => {
                video::execute_mix_delete(session, home, data_root, profile_name, params).await?
            }
            "video.games.search" => {
                video::search_creator_games(session, home, data_root, profile_name, params).await?
            }
            "video.pois.search" => {
                video::search_creator_pois(session, home, data_root, profile_name, params).await?
            }
            "video.tags.search" => {
                video::search_creator_hashtags(session, home, data_root, profile_name, params)
                    .await?
            }
            "video.item.info" => {
                video::get_creator_item_info(session, home, data_root, profile_name, params).await?
            }
            "video.comments.list" => {
                video::list_creator_comments(session, home, data_root, profile_name, params).await?
            }
            "video.interaction.preview" => {
                let operation = params
                    .get("operation")
                    .and_then(Value::as_str)
                    .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing operation."))?;
                let payload = params.get("payload").unwrap_or(&Value::Null);
                video::preview_interaction(home, data_root, profile_name, operation, payload)?
            }
            "video.interaction.execute" => {
                let operation = params
                    .get("operation")
                    .and_then(Value::as_str)
                    .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing operation."))?;
                video::execute_interaction_with_creator(
                    session,
                    creator_session,
                    home,
                    data_root,
                    profile_name,
                    operation,
                    params,
                )
                .await?
            }
            "page.doctor" => {
                diagnostics::ui_probe(session, home, data_root, profile_name, params).await?
            }
            "protocol.capture" => {
                let timeout = params
                    .get("timeout_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(600.0);
                diagnostics::protocol_capture(session, home, data_root, profile_name, timeout)
                    .await?
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }
}
