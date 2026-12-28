//! Chat feature services (conversations, collection, single send/like, batch send, extended IM ops, watch).

pub mod batch;
pub mod ops;
pub mod service;

pub use batch::{
    MIN_BATCH_INTERVAL_SECONDS, execute_batch, execute_batch_with, plan_batch,
    plan_batch_from_conversations,
};
pub use ops::{
    audio_text, core_info, execute_conversation_setting, execute_delete_conversation,
    execute_delete_message, execute_group_add, execute_group_create, execute_group_leave,
    execute_mark_read, execute_recall, plan_conversation_setting, plan_delete_conversation,
    plan_delete_message, plan_group_add, plan_group_create, plan_group_leave, plan_mark_read,
    plan_recall, read_index, watch, watch_with_context, watch_with_domain_lock,
};
pub use service::{
    PlanExecutionGuard, collect, conversations, execute_like, execute_like_with_readback,
    execute_send, execute_send_with, execute_send_with_readback, plan_like,
    plan_like_for_conversation, plan_send, plan_send_for_conversation, verify_like_readback,
    verify_send_readback,
};
