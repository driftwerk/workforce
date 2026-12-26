#[path = "api/support.rs"]
mod support;

#[path = "api/admin_tests.rs"]
mod admin_tests;

#[path = "api/admin_scope_routes.rs"]
mod admin_scope_routes;

#[path = "api/agent_rename_routes.rs"]
mod agent_rename_routes;

#[path = "api/agent_config_routes.rs"]
mod agent_config_routes;

#[path = "api/agent_config_elsewhere.rs"]
mod agent_config_elsewhere;

#[path = "api/authz_routes.rs"]
mod authz_routes;

#[path = "api/caller_identity_routes.rs"]
mod caller_identity_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_activity_routes.rs"]
mod desk_activity_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_folders_routes.rs"]
mod desk_folders_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_line_routes.rs"]
mod desk_line_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_plan_routes.rs"]
mod desk_plan_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_conversation_routes.rs"]
mod desk_conversation_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_link_routes.rs"]
mod desk_link_routes;

#[path = "api/desk_speech_routes.rs"]
mod desk_speech_routes;

#[path = "api/eval_routes.rs"]
mod eval_routes;

#[path = "api/llm_route_routes.rs"]
mod llm_route_routes;

#[path = "api/login_store_routes.rs"]
mod login_store_routes;

#[path = "api/monitor_routes.rs"]
mod monitor_routes;

#[path = "api/pair_routes.rs"]
mod pair_routes;

#[path = "api/person_routes.rs"]
mod person_routes;

#[cfg(feature = "postgres")]
#[path = "api/picture_routes.rs"]
mod picture_routes;

#[path = "api/schedule_routes.rs"]
mod schedule_routes;

#[path = "api/team_routes.rs"]
mod team_routes;

#[path = "api/session_routes.rs"]
mod session_routes;

#[path = "api/sentinel_asks_routes.rs"]
mod sentinel_asks_routes;

#[path = "api/settings_routes.rs"]
mod settings_routes;

#[path = "api/stats_routes.rs"]
mod stats_routes;

#[path = "api/trigger_routes.rs"]
mod trigger_routes;

#[path = "api/webhook_routes.rs"]
mod webhook_routes;

#[path = "api/slack_routes.rs"]
mod slack_routes;

#[path = "api/login_routes.rs"]
mod login_routes;

#[path = "api/lifecycle_routes.rs"]
mod lifecycle_routes;

#[path = "api/decision_routes.rs"]
mod decision_routes;

#[path = "api/token_log_routes.rs"]
mod token_log_routes;

#[path = "api/ws_routes.rs"]
mod ws_routes;

#[path = "api/node_routes.rs"]
mod node_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_floor_routes.rs"]
mod desk_floor_routes;

#[cfg(feature = "postgres")]
#[path = "api/desk_memory_routes.rs"]
mod desk_memory_routes;

#[path = "api/device_sockets.rs"]
mod device_sockets;

#[path = "api/device_invite_routes.rs"]
mod device_invite_routes;
