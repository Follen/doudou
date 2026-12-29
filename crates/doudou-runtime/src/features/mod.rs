//! Feature-layer services for chat, video, diagnostics, and broker dispatch.

pub mod auth;
pub mod auth_transfer;
pub mod chat;
pub mod diagnostics;
pub mod dispatch;
pub mod live;
pub mod video;

pub use auth::{
    AuthSurfaceState, QrConnectStatus, auth_refresh_qr, auth_sms_send, auth_sms_verify, auth_start,
    auth_status, auth_wait, encode_qr_matrix, encode_qr_png,
};
pub use auth_transfer::{
    AUTH_BUNDLE_SCHEMA, AuthCookieBundle, auth_export, auth_import, parse_auth_bundle,
};

pub use diagnostics::{
    DoctorOptions, diagnose_chat, diagnose_video, doctor, protocol_capture, ui_probe,
};
pub use dispatch::DefaultBrokerHandler;
