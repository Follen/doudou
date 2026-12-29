//! Chrome discovery, stealth launch, native async WebSocket CDP transport, and Douyin browser
//! session management.

pub mod cdp;
pub mod chrome;
pub mod fake;
pub mod session;

pub use cdp::{
    AxNode, CapturedNetworkExchange, CapturedWebSocketFrame, CdpBrowser, CdpConnection, CdpEvent,
    CdpPage, CdpPageOps, Cookie, DEFAULT_COMMAND_TIMEOUT, EvalWorld, FORBIDDEN_CDP_METHODS,
    FetchRequest, FetchResponse, FetchResponseKind, ISOLATED_WORLD_NAME, KeyEventSpec,
    KeyModifiers, LoadWait, MediaBlockMode, MouseButton, NetworkCaptureBuffer, ScreenshotClip,
    WsFrameBatch, parse_ax_tree_nodes, quad_center,
};
pub use chrome::{
    BrowserBrand, CHROME_BIN_ENV, CHROME_FLAGS_ENV, ChromeBinary, ChromeLaunchOptions,
    ChromeProcess, DEFAULT_LANG, DEFAULT_STARTUP_TIMEOUT, DEFAULT_WINDOW_SIZE, DevToolsEndpoint,
    DiscoverySource, LaunchMode, build_launch_args, build_launch_args_with_env,
    discover_all_chromes, discover_chrome, discover_chrome_with, infer_brand, is_linux_container,
    is_running_as_root, parse_chrome_flags, parse_devtools_active_port, parse_pe_fixed_file_info,
    parse_reg_query_default_value, parse_version_string, poll_json_version, probe_chrome_version,
};
pub use fake::{
    FakeBrowserSession, FakeCdpPage, MultiTabFakeSession, RecordedClick, RecordedEval,
    RecordedFileUpload, RecordedNodeFileUpload, RecordedWheel,
};
pub use session::{
    AuthPolicy, ChromeSession, DOUYIN_COOKIE_URLS, DOUYIN_IM_ORIGIN, DOUYIN_WEB_ORIGIN,
    DomainPageFactory, DomainRecoveryOutcome, IM_INIT_PATH_MARKER, IM_INIT_V2_PATH_MARKER,
    IM_USER_INFO_PATH_MARKER, IM_USER_MESSAGE_PATH_MARKER, LoginClassification, LoginStatus,
    ModeTransition, NavigationResult, PreserveUrl, SessionConfig, SessionMode, SessionStatus,
    TabDomain, TabStatus, TakeoverState, VerificationKind, contains_douyin_auth_cookie,
    is_allowed_douyin_cookie_domain, is_cdp_unhealthy_error,
};

const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<CdpConnection>();
    assert_send_sync::<CdpPage>();
    assert_send_sync::<FakeCdpPage>();
    assert_send_sync::<NetworkCaptureBuffer>();
    assert_send::<ChromeProcess>();
    assert_send::<CdpBrowser>();
    assert_send::<ChromeSession>();
    assert_send::<FakeBrowserSession>();
    assert_send::<MultiTabFakeSession>();
};
