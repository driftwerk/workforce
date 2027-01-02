//! Desk sessions: the real Claude Code and Codex terminals a hub runs for
//! the person at the machine, tracked through hooks and app-server events,
//! kept in a Postgres registry, and restored after a restart.

/// The log target each step of a session's start is said under: the hub's
/// default filter lets it through at info, and none of Desk's other info.
pub(crate) const STARTS: &str = "workforce_desk::starts";

pub mod account;
pub mod account_store;
mod adopt;
pub mod api;
pub mod applies;
pub mod asking;
pub mod assignment;
mod assignment_api;
pub mod assignment_store;
pub mod attachments;
pub mod away;
mod background;
pub mod board;
mod board_api;
pub mod board_store;
pub mod board_sync;
pub mod board_sync_store;
pub mod boss_ask;
pub mod boss_ask_store;
pub mod boss_notice;
pub mod boss_outbox;
pub mod boss_shell;
pub mod boss_watch;
pub mod breaker;
pub mod budget_store;
pub mod charge;
mod charge_api;
pub mod charge_store;
mod claude;
pub mod close_asked_store;
mod codex;
mod codex_session;
pub mod computer;
pub mod connections;
pub mod conversations;
pub mod covered;
pub mod crew;
mod crew_api;
mod crew_store;
mod cwd;
pub mod decision;
pub mod decision_store;
pub mod deps;
mod devin;
mod devin_config;
pub mod dialog;
pub mod directive;
pub mod directive_store;
pub mod engine;
pub mod engine_accounts;
pub mod everything;
pub mod find;
mod first_run;
pub mod floor;
pub mod folders;
mod gh_shim;
pub mod gist;
pub mod github_sync;
pub mod given;
mod given_store;
pub mod goal;
pub mod goal_store;
pub mod grant;
mod grant_api;
pub mod grant_store;
pub mod handed;
pub mod handed_store;
pub mod handoff;
pub mod hold_store;
pub mod holder;
pub mod identity;
pub mod issues;
pub mod knows;
mod knows_api;
pub mod knows_collect;
pub mod knows_items;
pub mod knows_outside;
pub mod knows_store;
pub mod leader;
pub mod ledger;
pub mod ledger_store;
pub mod limit;
pub mod line;
mod line_api;
pub mod line_store;
pub mod lineage_store;
pub mod local;
pub mod machine_spent_store;
pub mod masked_rows;
pub mod memory;
pub mod memory_carry_store;
pub mod memory_derive_store;
pub mod memory_index_store;
pub mod memory_store;
pub mod merging;
pub mod mode;
pub mod model;
pub mod monitor_held_store;
mod move_api;
pub mod move_store;
pub mod moves;
pub mod mutes;
pub mod needs_you;
pub mod needs_you_store;
pub mod never;
pub mod open_item;
pub mod open_item_store;
pub mod opened;
pub mod opened_store;
pub mod overview;
pub mod phone;
pub mod phone_api;
pub mod phone_message_store;
pub mod phone_store;
pub mod picture;
pub mod picture_store;
pub mod plan;
mod plan_api;
pub mod plan_group;
pub mod plan_store;
mod pool;
#[cfg(test)]
mod pool_tests;
pub mod pr_review_store;
pub mod preference;
pub mod preference_store;
mod procs;
pub mod providers;
mod pty;
pub mod questions;
pub mod reads;
pub mod realtime;
pub mod repos;
mod repos_api;
pub mod rooms;
pub mod run;
pub mod said_done_store;
pub mod scope;
pub mod sees;
mod service;
pub mod shown_request;
pub mod sight;
pub mod speech;
pub mod state;
pub mod store;
#[cfg(test)]
mod testing;
pub mod ticket_comments;
pub mod ticket_dev;
pub mod ticket_files;
pub mod ticket_history;
pub mod ticket_markdown;
mod token_pipe;
mod transcript;
pub mod update;
pub mod update_brief;
pub mod update_cadence;
pub mod update_routine;
pub mod update_store;
pub mod update_write;
pub mod usage;
pub mod voices;
mod vt;
pub mod worktree;

pub use adopt::HubInternal;
pub use api::{router, sessions_router, Authorize, Signed};
pub use claude::DIALOG_HOLD;
pub use conversations::{
    Active, Author, Close, Closed, ConversationError, ConversationRead, ConversationUnread,
    Conversations, Copied, CopyToChat, Cursor, Delete, Deleted, FoundThread, FoundThreads, Match,
    MatchKind, Matches, Page, PutRead, Said, SavedMemory, Snippet, Speaker, SpeakerKind, Thread,
    ThreadMark, ThreadMatch, ThreadOrigin, Threads, ThreadsCursor, ThreadsPage, ThreadsSearch,
};
pub use crew_store::CheckIn;
/// Where Devin keeps its data, from the environment given.
pub use devin_config::data_folder as devin_data_folder;
/// Where the person's own Devin config is, from the environment given.
pub use devin_config::person_path as devin_person_config;
pub use knows_api::knows_router;
pub use providers::{AccountError, Accounts, Fields, Serving, Spec, Standing};
pub use realtime::{KeySource, Provider, Realtime};
pub use service::KnowsGather;
pub use service::{
    agent_subject, plan_subject, pool_subject, session_subject, AgentSpend, AgentVerdict, Boss,
    BreakerOf, BreakerView, BudgetPatch, BudgetView, BudgetsView, ChargeView, DialogAnswerer,
    NewBudget, Rules,
};
pub use service::{check_hub_id, check_hub_url, hub_id_for_url, LinkBoard};
pub use service::{
    local_agent_item, session_item, Clearing, Closing, Desk, DeskError, Floor, Group, Hidden,
    HolderOptions, Import, Imported, KeptSession, Layout, LedgerPage, LineError, MemoryHitView,
    MemorySearch, NewTerminal, Options, Recollection, Removal, Removed, RestorePolicy,
    Sender as LineSender, SessionMcp, SessionMemory, SpendQuery, TerminalPatch, TerminalState,
    TerminalView, Ungrouped, Words, UNGROUPED, UNGROUPED_NAME,
};
pub use service::{still_starting, ALREADY_ANSWERED, ASKED_IN_TERMINAL, STARTED_ALREADY, STARTING};
pub use service::{AccountAnswer, AccountMoment, AccountRead};
pub use service::{
    AssignTo, BoardPatch, ChargedTo, Found, MachineSessionFor, Move, NewBoard, NewSessionFor,
    NewTicket, StartText, TicketPatch, TicketQuery, TicketView,
};
pub use service::{
    BossLimits, Changed, NewPlan, OnDrop, PlanDetail, PlanEdit, PlanSummary, PlanTicketView,
    Regrouped, StartRefused, Started,
};
pub use service::{CommentPost, FileBytes, PostVia, READ_FRESH};
pub use service::{EffectView, HandoverView, MoveAsk, MoveCommit, MoveDone, MovePreview, SentNote};
pub use service::{GrantView, GrantWritten, GrantsView, Native, Paused};
pub use service::{HandedOff, HandoffPreview, Hop, LineageView};
pub use service::{
    ProcessRow, ProcessTree, Processes, RecordInfo, Sample, SightOptions, Transcript,
    TranscriptAsk, Unshown,
};
pub use speech::{
    Audio, Hear, Language, Lookup, Speak, SpeakError, Speech, SpeechProvider, Unspoken, VoiceKey,
};
pub use store::DeskStore;
pub use token_pipe::private_run_dir;
/// The project a folder belongs to, by git (an update names a session's
/// repository by it).
pub use worktree::git_project;
