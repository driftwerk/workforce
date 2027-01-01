//! The services a person connects on Desk, and where each one's keys are
//! kept. Every path here is one the adapter already reads and
//! `credential_catalog()` already lists: Connections is a view over the
//! vault and invents no paths.
//!
//! A service holds several connections, each an instance of its adapter at
//! the adapter's own multi-instance prefix (`skills/jira/workspaces/<key>/`).
//! The flat paths (`skills/jira/api_token`) are where a connection was kept
//! before; Connections moves one it finds to the instance `default`, which
//! is the name the adapters already give flat mode. A Slack connection is
//! one workspace the person signed in to: their own token, at their tier.

use serde::Serialize;
use workforce_common::settings::VaultSource;

/// How a connector is signed in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    /// The fields below.
    Fields,
    /// GitHub's device flow, or a token in the fields.
    Github,
    /// The service's own sign-in page, on the person's own app
    /// ([`super::app`]).
    App,
}

/// One thing the person types to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Field {
    pub name: &'static str,
    pub label: &'static str,
    pub secret: bool,
    pub required: bool,
    pub placeholder: &'static str,
    /// Where a flat connection kept it, as the adapter reads it (before any
    /// `users/<id>/`).
    #[serde(skip)]
    pub path: &'static str,
    /// Where an instance keeps it, under `<prefix><key>/`.
    #[serde(skip)]
    pub sub: &'static str,
}

const fn secret(
    name: &'static str,
    label: &'static str,
    path: &'static str,
    sub: &'static str,
) -> Field {
    Field {
        name,
        label,
        secret: true,
        required: true,
        placeholder: "",
        path,
        sub,
    }
}

const fn plain(
    name: &'static str,
    label: &'static str,
    placeholder: &'static str,
    path: &'static str,
    sub: &'static str,
) -> Field {
    Field {
        name,
        label,
        secret: false,
        required: true,
        placeholder,
        path,
        sub,
    }
}

const fn optional(field: Field) -> Field {
    Field {
        required: false,
        ..field
    }
}

/// A service agents can be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connector {
    /// The adapter's `tool_prefix` and catalog name.
    pub id: &'static str,
    pub name: &'static str,
    /// One line on what it gives agents.
    pub about: &'static str,
    pub sign_in: SignIn,
    pub fields: &'static [Field],
    /// Every path a flat connection holds, so a disconnect removes it all.
    pub held: &'static [&'static str],
    /// The flat path whose value means it is connected.
    pub primary: &'static str,
    /// Where its instances are kept (`skills/jira/workspaces/`); `None`
    /// for a service of one connection.
    pub prefix: Option<&'static str>,
    /// Every path an instance holds under `<prefix><key>/`, its name
    /// ([`LABEL`]) aside.
    pub subs: &'static [&'static str],
    /// The one whose value means the instance is connected.
    pub primary_sub: &'static str,
    /// The field that says where it is (a site, an address), shown beside
    /// its name.
    pub site: Option<&'static str>,
    /// What a new connection's name should be, as the form says.
    pub name_hint: &'static str,
    /// Settings beside its keys that its adapter reads (not asked for by
    /// the form): where a single connection kept each, and where an
    /// instance does, under `<prefix><key>/`.
    pub extras: &'static [(&'static str, &'static str)],
    /// How the person renews their approval at the service, for one whose
    /// approval lapses (a bank's): when it was given is kept as
    /// [`CONSENTED_AT`] when it is first connected, and again only when
    /// they say they renewed it.
    pub renewal: Option<Renewal>,
    /// It only ever reads: there is nothing to allow writes to.
    pub reads_only: bool,
}

/// How a service's approval, which lapses, is renewed: by the person, at
/// the service. The service doesn't say when it lapses, so Desk estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Renewal {
    /// Who holds the approval, as the person knows them: "BankSync".
    pub service: &'static str,
    /// What the approval is called: "Bank approval".
    pub label: &'static str,
    /// Where it is renewed.
    pub page: &'static str,
    /// The button that opens it.
    pub open: &'static str,
    /// What renewing takes, and that Desk takes the person's word for it.
    pub about: &'static str,
    /// The button the person presses once they have.
    pub done: &'static str,
}

/// Where a connection whose approval lapses keeps when it was last given.
pub const CONSENTED_AT: &str = "consented_at";

/// BankSync's web app: where a bank's keys are made and its approval
/// renewed.
pub const BANKSYNC_APP: &str = "https://app.banksync.io";

/// Where an instance keeps the name the person gave it.
pub const LABEL: &str = "label";

/// The instance a flat connection becomes: the one the adapters already
/// expose flat mode as.
pub const DEFAULT_INSTANCE: &str = "default";

const GOOGLE_HELD: &[&str] = &[
    "skills/google/workspaces/default/refresh_token",
    "skills/google/workspaces/default/access_token",
    "skills/google/workspaces/default/expires_at",
    "skills/google/workspaces/default/scopes",
    "skills/google/workspaces/default/email",
    "skills/google/workspaces/default/account_id",
    "skills/google/workspaces/default/client_id",
];

const FREEAGENT_HELD: &[&str] = &[
    "skills/freeagent/workspaces/default/refresh_token",
    "skills/freeagent/workspaces/default/access_token",
    "skills/freeagent/workspaces/default/expires_at",
    "skills/freeagent/workspaces/default/scopes",
    "skills/freeagent/workspaces/default/company",
    "skills/freeagent/workspaces/default/company_id",
    "skills/freeagent/workspaces/default/client_id",
];

const GITHUB_FIELDS: &[Field] = &[secret(
    "token",
    "Personal access token",
    "skills/github/token",
    "token",
)];
const EMAIL_FIELDS: &[Field] = &[
    plain(
        "username",
        "Email address",
        "sarah@acme.example",
        "skills/email/accounts/default/username",
        "username",
    ),
    secret(
        "password",
        "App password",
        "skills/email/accounts/default/password",
        "password",
    ),
    plain(
        "imap_host",
        "IMAP server",
        "imap.gmail.com",
        "skills/email/accounts/default/imap_host",
        "imap_host",
    ),
    // The loader skips an account without one.
    plain(
        "smtp_host",
        "SMTP server",
        "smtp.gmail.com",
        "skills/email/accounts/default/smtp_host",
        "smtp_host",
    ),
];
const JIRA_FIELDS: &[Field] = &[
    plain(
        "site",
        "Site",
        "acme.atlassian.net",
        "skills/jira/site",
        "site",
    ),
    plain(
        "email",
        "Email",
        "sarah@acme.example",
        "skills/jira/email",
        "email",
    ),
    secret(
        "api_token",
        "API token",
        "skills/jira/api_token",
        "api_token",
    ),
];
const LINEAR_FIELDS: &[Field] = &[secret(
    "api_key",
    "API key",
    "skills/linear/api_key",
    "api_key",
)];
const DATADOG_FIELDS: &[Field] = &[
    secret("api_key", "API key", "skills/datadog/api_key", "api_key"),
    secret(
        "app_key",
        "Application key",
        "skills/datadog/app_key",
        "app_key",
    ),
    optional(plain("site", "Site", "us1", "skills/datadog/site", "site")),
];
const CLOUDFLARE_FIELDS: &[Field] = &[
    secret(
        "api_token",
        "API token",
        "skills/cloudflare/api_token",
        "api_token",
    ),
    optional(plain(
        "account_id",
        "Account ID",
        "32-character id from the dashboard URL",
        "skills/cloudflare/account_id",
        "account_id",
    )),
];
const METABASE_FIELDS: &[Field] = &[
    plain(
        "site_url",
        "Address",
        "https://metabase.acme.example",
        "skills/metabase/site_url",
        "site_url",
    ),
    secret("api_key", "API key", "skills/metabase/api_key", "api_key"),
];
const GRAFANA_FIELDS: &[Field] = &[
    plain(
        "site_url",
        "Address",
        "https://grafana.acme.example",
        "skills/grafana/site_url",
        "site_url",
    ),
    secret(
        "api_token",
        "Service account token",
        "skills/grafana/api_token",
        "api_token",
    ),
    optional(plain(
        "access_client_id",
        "Cloudflare Access client ID",
        "Only behind Cloudflare Access: <id>.access",
        "skills/grafana/access_client_id",
        "access_client_id",
    )),
    optional(secret(
        "access_client_secret",
        "Cloudflare Access client secret",
        "skills/grafana/access_client_secret",
        "access_client_secret",
    )),
];

const GITHUB_HELD: &[&str] = &["skills/github/token"];
const EMAIL_HELD: &[&str] = &[
    "skills/email/accounts/default/username",
    "skills/email/accounts/default/password",
    "skills/email/accounts/default/imap_host",
    "skills/email/accounts/default/smtp_host",
];
const JIRA_HELD: &[&str] = &[
    "skills/jira/site",
    "skills/jira/email",
    "skills/jira/api_token",
];
const LINEAR_HELD: &[&str] = &["skills/linear/api_key"];
const SLACK_HELD: &[&str] = &[
    "skills/slack/workspaces/default/user_token",
    "skills/slack/workspaces/default/scopes",
    "skills/slack/workspaces/default/team",
    "skills/slack/workspaces/default/team_before",
    "skills/slack/workspaces/default/team_id",
    "skills/slack/workspaces/default/user",
    "skills/slack/workspaces/default/user_id",
    "skills/slack/workspaces/default/url",
    "skills/slack/workspaces/default/client_id",
    "skills/slack/workspaces/default/client_secret",
];
const DATADOG_HELD: &[&str] = &[
    "skills/datadog/api_key",
    "skills/datadog/app_key",
    "skills/datadog/site",
];
const CLOUDFLARE_HELD: &[&str] = &[
    "skills/cloudflare/api_token",
    "skills/cloudflare/account_id",
];
const ELEVENLABS_FIELDS: &[Field] = &[
    secret("api_key", "API key", "skills/elevenlabs/api_key", "api_key"),
    optional(plain(
        "region",
        "Region",
        "Only for a data-residency account: us, eu, in or sg",
        "skills/elevenlabs/region",
        "region",
    )),
];
const ELEVENLABS_HELD: &[&str] = &["skills/elevenlabs/api_key", "skills/elevenlabs/region"];
const FISH_AUDIO_FIELDS: &[Field] = &[secret(
    "api_key",
    "API key",
    "skills/fish_audio/api_key",
    "api_key",
)];
const FISH_AUDIO_HELD: &[&str] = &["skills/fish_audio/api_key"];
const SEEDANCE_FIELDS: &[Field] = &[
    secret("api_key", "API key", "skills/seedance/api_key", "api_key"),
    optional(plain(
        "region",
        "Region",
        "Where the key was made: asia (the usual), eu or china",
        "skills/seedance/region",
        "region",
    )),
];
const SEEDANCE_HELD: &[&str] = &["skills/seedance/api_key", "skills/seedance/region"];
const SEEDREAM_FIELDS: &[Field] = &[
    secret("api_key", "API key", "skills/seedream/api_key", "api_key"),
    optional(plain(
        "region",
        "Region",
        "Where the key was made: asia (the usual), eu or china",
        "skills/seedream/region",
        "region",
    )),
];
const SEEDREAM_HELD: &[&str] = &["skills/seedream/api_key", "skills/seedream/region"];
const BANK_FIELDS: &[Field] = &[
    secret(
        "api_key",
        "BankSync API key",
        "skills/bank/api_key",
        "api_key",
    ),
    plain("bank", "Bank", "NatWest", "skills/bank/bank", "bank"),
];
const BANK_HELD: &[&str] = &[
    "skills/bank/api_key",
    "skills/bank/bank",
    "skills/bank/consented_at",
];
const METABASE_HELD: &[&str] = &["skills/metabase/site_url", "skills/metabase/api_key"];
const GRAFANA_HELD: &[&str] = &[
    "skills/grafana/site_url",
    "skills/grafana/api_token",
    "skills/grafana/access_client_id",
    "skills/grafana/access_client_secret",
];

/// The connectors of v1, in the order Settings lists them.
pub const CATALOG: &[Connector] = &[
    Connector {
        id: "github",
        name: "GitHub",
        about: "Repositories, issues and pull requests.",
        sign_in: SignIn::Github,
        fields: GITHUB_FIELDS,
        held: GITHUB_HELD,
        primary: "skills/github/token",
        prefix: Some("skills/github/workspaces/"),
        subs: &["token"],
        primary_sub: "token",
        site: None,
        name_hint: "The organisation or account it works in, like acme",
        extras: &[
            ("skills/github/base_url", "base_url"),
            ("skills/github/app_id", "app_id"),
            ("skills/github/app_private_key", "app_private_key"),
        ],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "google",
        name: "Google",
        about: "Gmail, Calendar, Drive, Docs and Sheets.",
        sign_in: SignIn::App,
        fields: &[],
        held: GOOGLE_HELD,
        primary: "skills/google/workspaces/default/refresh_token",
        prefix: Some("skills/google/workspaces/"),
        subs: &[
            "refresh_token",
            "access_token",
            "expires_at",
            "scopes",
            "email",
            "account_id",
            "client_id",
        ],
        primary_sub: "refresh_token",
        site: None,
        name_hint: "Work, Personal",
        extras: &[],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "freeagent",
        name: "FreeAgent",
        about:
            "Your business accounts: bank balances and transactions, invoices, bills and expenses.",
        sign_in: SignIn::App,
        fields: &[],
        held: FREEAGENT_HELD,
        primary: "skills/freeagent/workspaces/default/refresh_token",
        prefix: Some("skills/freeagent/workspaces/"),
        subs: &[
            "refresh_token",
            "access_token",
            "expires_at",
            "scopes",
            "company",
            "company_id",
            "client_id",
        ],
        primary_sub: "refresh_token",
        site: None,
        name_hint: "The business, like Harbor",
        extras: &[],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "email",
        name: "Email",
        about: "Reads and sends mail from one mailbox, over IMAP and SMTP.",
        sign_in: SignIn::Fields,
        fields: EMAIL_FIELDS,
        held: EMAIL_HELD,
        primary: "skills/email/accounts/default/password",
        prefix: Some("skills/email/accounts/"),
        subs: &["username", "password", "imap_host", "smtp_host"],
        primary_sub: "password",
        site: None,
        name_hint: "Work, Personal",
        extras: &[
            ("skills/email/accounts/default/imap_port", "imap_port"),
            ("skills/email/accounts/default/smtp_port", "smtp_port"),
            ("skills/email/accounts/default/tls", "tls"),
            ("skills/email/accounts/default/display_name", "display_name"),
            (
                "skills/email/accounts/default/connect_timeout_secs",
                "connect_timeout_secs",
            ),
            (
                "skills/email/accounts/default/command_timeout_secs",
                "command_timeout_secs",
            ),
        ],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "jira",
        name: "Jira",
        about: "Issues, boards and sprints.",
        sign_in: SignIn::Fields,
        fields: JIRA_FIELDS,
        held: JIRA_HELD,
        primary: "skills/jira/api_token",
        prefix: Some("skills/jira/workspaces/"),
        subs: &["site", "email", "api_token"],
        primary_sub: "api_token",
        site: Some("site"),
        name_hint: "Acme",
        extras: &[("skills/jira/default_project", "default_project")],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "linear",
        name: "Linear",
        about: "Issues, projects and cycles.",
        sign_in: SignIn::Fields,
        fields: LINEAR_FIELDS,
        held: LINEAR_HELD,
        primary: "skills/linear/api_key",
        prefix: Some("skills/linear/workspaces/"),
        subs: &["api_key"],
        primary_sub: "api_key",
        site: None,
        name_hint: "Acme",
        extras: &[("skills/linear/default_team_id", "default_team_id")],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "slack",
        name: "Slack",
        about: "Your direct messages, mentions and the channels you choose, read as you; one connection per workspace.",
        sign_in: SignIn::App,
        fields: &[],
        held: SLACK_HELD,
        primary: "skills/slack/workspaces/default/user_token",
        prefix: Some("skills/slack/workspaces/"),
        subs: &[
            "user_token",
            "scopes",
            "team",
            "team_before",
            "team_id",
            "user",
            "user_id",
            "url",
            "client_id",
            "client_secret",
        ],
        primary_sub: "user_token",
        site: None,
        name_hint: "The workspace, like Acme",
        extras: &[],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "datadog",
        name: "Datadog",
        about: "Logs, metrics and monitors.",
        sign_in: SignIn::Fields,
        fields: DATADOG_FIELDS,
        held: DATADOG_HELD,
        primary: "skills/datadog/api_key",
        prefix: Some("skills/datadog/accounts/"),
        subs: &["api_key", "app_key", "site"],
        primary_sub: "api_key",
        site: Some("site"),
        name_hint: "Production",
        extras: &[("skills/datadog/base_url", "base_url")],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "cloudflare",
        name: "Cloudflare",
        about: "Traffic, cache and security analytics for your zones. Read only: nothing at Cloudflare can change.",
        sign_in: SignIn::Fields,
        fields: CLOUDFLARE_FIELDS,
        held: CLOUDFLARE_HELD,
        primary: "skills/cloudflare/api_token",
        prefix: Some("skills/cloudflare/accounts/"),
        subs: &["api_token", "account_id"],
        primary_sub: "api_token",
        site: None,
        name_hint: "Production",
        extras: &[],
        renewal: None,
        reads_only: true,
    },
    Connector {
        id: "metabase",
        name: "Metabase",
        about: "Questions, dashboards and SQL on your Metabase.",
        sign_in: SignIn::Fields,
        fields: METABASE_FIELDS,
        held: METABASE_HELD,
        primary: "skills/metabase/api_key",
        prefix: Some("skills/metabase/instances/"),
        subs: &["site_url", "api_key"],
        primary_sub: "api_key",
        site: Some("site_url"),
        name_hint: "Acme",
        extras: &[
            ("skills/metabase/max_query_rows", "max_query_rows"),
            ("skills/metabase/access_client_id", "access_client_id"),
            (
                "skills/metabase/access_client_secret",
                "access_client_secret",
            ),
        ],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "grafana",
        name: "Grafana",
        about: "Logs, metrics, traces and alerts through your Grafana: Loki, Prometheus and Tempo.",
        sign_in: SignIn::Fields,
        fields: GRAFANA_FIELDS,
        held: GRAFANA_HELD,
        primary: "skills/grafana/api_token",
        prefix: Some("skills/grafana/instances/"),
        subs: &[
            "site_url",
            "api_token",
            "access_client_id",
            "access_client_secret",
        ],
        primary_sub: "api_token",
        site: Some("site_url"),
        name_hint: "Production",
        extras: &[],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "bank",
        name: "Bank",
        about: "Your own bank accounts' balances and transactions, through BankSync. Read only: nothing can move money.",
        sign_in: SignIn::Fields,
        fields: BANK_FIELDS,
        held: BANK_HELD,
        primary: "skills/bank/api_key",
        prefix: Some("skills/bank/workspaces/"),
        subs: &["api_key", "bank", CONSENTED_AT],
        primary_sub: "api_key",
        site: Some("bank"),
        name_hint: "NatWest",
        extras: &[("skills/bank/consented_at", CONSENTED_AT)],
        renewal: Some(Renewal {
            service: "BankSync",
            label: "Bank approval",
            page: BANKSYNC_APP,
            open: "Open BankSync",
            about: "Renew the approval in BankSync: it takes you to your bank to approve it again. BankSync tells Desk when an approval has lapsed but not when it will, so Desk counts about 90 days from when you renewed it, to remind you.",
            done: "I’ve renewed it, check it",
        }),
        reads_only: true,
    },
    Connector {
        id: "elevenlabs",
        name: "ElevenLabs",
        about: "Speech, sound effects and music your agents make. What they make is charged to your ElevenLabs account.",
        sign_in: SignIn::Fields,
        fields: ELEVENLABS_FIELDS,
        held: ELEVENLABS_HELD,
        primary: "skills/elevenlabs/api_key",
        prefix: Some("skills/elevenlabs/workspaces/"),
        subs: &["api_key", "region"],
        primary_sub: "api_key",
        site: None,
        name_hint: "Studio",
        extras: &[
            ("skills/elevenlabs/speech_model", "speech_model"),
            (
                "skills/elevenlabs/sound_effects_model",
                "sound_effects_model",
            ),
            ("skills/elevenlabs/music_model", "music_model"),
        ],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "fish_audio",
        name: "Fish Audio",
        about: "Speech your agents make. What they make is charged to your Fish Audio account.",
        sign_in: SignIn::Fields,
        fields: FISH_AUDIO_FIELDS,
        held: FISH_AUDIO_HELD,
        primary: "skills/fish_audio/api_key",
        prefix: Some("skills/fish_audio/workspaces/"),
        subs: &["api_key"],
        primary_sub: "api_key",
        site: None,
        name_hint: "Studio",
        extras: &[("skills/fish_audio/speech_model", "speech_model")],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "seedance",
        name: "Seedance",
        about: "Videos your agents make from words and images. What they make is charged to your ByteDance ModelArk account.",
        sign_in: SignIn::Fields,
        fields: SEEDANCE_FIELDS,
        held: SEEDANCE_HELD,
        primary: "skills/seedance/api_key",
        prefix: Some("skills/seedance/workspaces/"),
        subs: &["api_key", "region"],
        primary_sub: "api_key",
        site: None,
        name_hint: "Studio",
        extras: &[("skills/seedance/video_model", "video_model")],
        renewal: None,
        reads_only: false,
    },
    Connector {
        id: "seedream",
        name: "Seedream",
        about: "Images your agents make and edit. What they make is charged to your ByteDance ModelArk account.",
        sign_in: SignIn::Fields,
        fields: SEEDREAM_FIELDS,
        held: SEEDREAM_HELD,
        primary: "skills/seedream/api_key",
        prefix: Some("skills/seedream/workspaces/"),
        subs: &["api_key", "region"],
        primary_sub: "api_key",
        site: None,
        name_hint: "Studio",
        extras: &[("skills/seedream/image_model", "image_model")],
        renewal: None,
        reads_only: false,
    },
];

pub fn find(id: &str) -> Option<&'static Connector> {
    CATALOG.iter().find(|c| c.id == id)
}

impl Connector {
    /// Whether it holds several connections.
    pub fn named(&self) -> bool {
        self.prefix.is_some()
    }

    /// Where `sub` of instance `key` is kept; a service of one connection
    /// keeps `sub`'s field at its flat path.
    pub fn at(&self, key: &str, sub: &str) -> String {
        match self.prefix {
            Some(prefix) => format!("{prefix}{key}/{sub}"),
            None => self
                .fields
                .iter()
                .find(|f| f.sub == sub)
                .map_or(self.primary, |f| f.path)
                .to_string(),
        }
    }

    /// Where `field` of instance `key` is kept.
    pub fn field_at(&self, field: &Field, key: &str) -> String {
        match self.prefix {
            Some(_) => self.at(key, field.sub),
            None => field.path.to_string(),
        }
    }

    /// Where setting `extra` of instance `key` is kept.
    pub fn extra_at(&self, (flat, sub): (&str, &str), key: &str) -> String {
        match self.prefix {
            Some(_) => self.at(key, sub),
            None => flat.to_string(),
        }
    }

    /// The path whose value means instance `key` is connected.
    pub fn primary_at(&self, key: &str) -> String {
        match self.prefix {
            Some(_) => self.at(key, self.primary_sub),
            None => self.primary.to_string(),
        }
    }

    /// Every path instance `key` holds, its name with them.
    pub fn held_at(&self, key: &str) -> Vec<String> {
        match self.prefix {
            Some(_) => self
                .subs
                .iter()
                .chain(self.extras.iter().map(|(_, sub)| sub))
                .chain([&LABEL])
                .map(|sub| self.at(key, sub))
                .collect(),
            None => self.held.iter().map(|p| p.to_string()).collect(),
        }
    }

    /// Where instance `key`'s name is kept; a service of one connection
    /// keeps none.
    pub fn label_at(&self, key: &str) -> Option<String> {
        self.prefix.map(|_| self.at(key, LABEL))
    }

    /// The key of the instance the logical path `path` is part of.
    pub fn key_of<'a>(&self, path: &'a str) -> Option<&'a str> {
        let rest = path.strip_prefix(self.prefix?)?;
        let (key, _) = rest.split_once('/')?;
        (!key.is_empty()).then_some(key)
    }

    /// The tiers a connection at `agent_level` is kept in, the one written
    /// first. The second is what was there before Connections: a key saved
    /// at the bare tier, which still counts and is what a disconnect at
    /// that level removes.
    pub fn tiers(&self, agent_level: bool) -> [VaultSource; 2] {
        match agent_level {
            false => [VaultSource::GlobalPerUser, VaultSource::Global],
            true => [VaultSource::AgentPerUser, VaultSource::AgentSpecific],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_path_is_one_the_vault_editor_already_offers() {
        let offered: Vec<String> = crate::skill_loader::credential_catalog()
            .into_iter()
            .map(|e| e.template)
            .collect();
        let known = |path: &str| {
            offered.iter().any(|t| {
                t == path
                    || match t.split_once('{') {
                        // A template: `skills/email/accounts/{account}/username`.
                        Some((head, rest)) => rest.split_once('}').is_some_and(|(_, tail)| {
                            path.starts_with(head) && path.ends_with(tail)
                        }),
                        None => false,
                    }
            })
        };
        for c in CATALOG {
            assert!(
                crate::skill_loader::builtin_skill_catalog()
                    .iter()
                    .any(|m| m.tool_prefix == c.id),
                "{} is a built-in adapter",
                c.id
            );
            for path in c.held.iter().chain([&c.primary]) {
                assert!(known(path), "{path} is in credential_catalog()");
            }
            for f in c.fields {
                assert!(c.held.contains(&f.path), "{} holds {}", c.id, f.path);
            }
            // Every instance path, its name with them.
            for path in c.held_at("acme") {
                assert!(known(&path), "{path} is in credential_catalog()");
            }
            for f in c.fields {
                assert!(
                    c.held_at("acme").contains(&c.field_at(f, "acme")),
                    "{} holds {}",
                    c.id,
                    f.name
                );
            }
            if c.named() {
                assert_eq!(c.key_of(&c.primary_at("acme")), Some("acme"));
            }
            // Each setting an instance holds is one the vault editor offers.
            for (_, sub) in c.extras {
                assert!(known(&c.at("acme", sub)), "{} holds {sub}", c.id);
            }
        }
    }

    #[test]
    fn a_flat_connection_becomes_the_default_instance_the_adapters_already_name() {
        // Email, Google, FreeAgent and Slack always kept theirs at `default`.
        for id in ["email", "google", "freeagent", "slack"] {
            let c = find(id).unwrap();
            assert_eq!(c.primary, c.primary_at(DEFAULT_INSTANCE), "{id}");
        }
        let jira = find("jira").unwrap();
        assert_eq!(
            jira.primary_at("acme"),
            "skills/jira/workspaces/acme/api_token"
        );
        assert_eq!(
            jira.label_at("acme").as_deref(),
            Some("skills/jira/workspaces/acme/label")
        );
        let slack = find("slack").unwrap();
        assert_eq!(
            slack.primary_at("acme"),
            "skills/slack/workspaces/acme/user_token"
        );
    }

    #[test]
    fn every_path_may_be_a_persons() {
        for c in CATALOG {
            for path in c.held {
                assert!(
                    !crate::vault_policy::is_shared_only(path),
                    "{path} may be written per person"
                );
            }
        }
        let linear = find("linear").unwrap();
        assert_eq!(linear.tiers(false)[0], VaultSource::GlobalPerUser);
        assert_eq!(linear.tiers(true)[0], VaultSource::AgentPerUser);
    }
}
