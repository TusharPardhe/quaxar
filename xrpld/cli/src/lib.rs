//! The `quaxar` command-line client: subcommands that talk to a running
//! node over JSON-RPC, plus local tools (config check, keys, benchmarks).
//!
//! `quaxar-main` parses the arguments with [`cli_command`], runs the
//! snapshot commands itself (they need the node store), and hands every
//! other command to [`execute`].

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

pub mod account;
pub mod admin;
pub mod amendments;
pub mod benchmark;
pub mod config_check;
pub mod db_stats;
pub mod dex;
pub mod doctor;
pub mod interactive;
pub mod ledger;
pub mod logo;
pub mod logs;
pub mod node;
pub mod public_url;
pub mod rpc;
pub mod rpc_cmd;
pub mod tx;
pub mod ui;
pub mod validator_keys;
pub mod version;

pub use rpc::{CliError, Rpc};

/// Command succeeded.
pub const EXIT_OK: u8 = 0;
/// Command failed: RPC error, node unreachable, check failed.
pub const EXIT_FAILURE: u8 = 1;
/// Bad command line (unknown command, bad flag, missing argument).
pub const EXIT_USAGE: u8 = 2;
/// `health`: the node answers but is not healthy (syncing, few peers,
/// old validated ledger, amendment blocked, high load).
pub const EXIT_DEGRADED: u8 = 3;

const AFTER_HELP: &str = "\
Starting the node:
  quaxar --conf <file> [startup flags]   start the node (no subcommand)
  quaxar run --help                      list the startup flags

rippled-style RPC: any rippled command-line method also works, e.g.
  quaxar server_info    quaxar account_info <address>    quaxar ledger_closed

Global flags: --json (machine-readable output), --no-color, --rpc-url, --conf.
Exit codes: 0 ok, 1 failure, 2 usage error, 3 health degraded.
Full reference: docs/CLI.md";

#[derive(Parser, Debug)]
#[command(
    name = "quaxar",
    about = "quaxar: an XRP Ledger node and its command-line client",
    version,
    after_help = AFTER_HELP,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// RPC endpoint URL [default: the admin port in the config, else http://127.0.0.1:5005]
    #[arg(long, global = true, value_name = "URL")]
    pub rpc_url: Option<String>,

    /// Config file (used to find the RPC port, the log file and for checks)
    #[arg(long, short, global = true, value_name = "FILE")]
    pub conf: Option<String>,

    /// Print machine-readable JSON on stdout and nothing else
    #[arg(long, global = true)]
    pub json: bool,

    /// Do not use colour (also off when NO_COLOR is set or output is not a terminal)
    #[arg(long, global = true)]
    pub no_color: bool,
}

/// Default RPC URL when neither `--rpc-url` nor a config port is found.
pub const DEFAULT_RPC_URL: &str = "http://127.0.0.1:5005";

#[derive(Subcommand, Debug)]
pub enum Command {
    // ── Node ────────────────────────────────────────────────────────────
    /// Node overview: state, ledgers, peers, uptime, fee
    Status {
        /// Refresh until Ctrl+C
        #[arg(long, short)]
        watch: bool,
        /// Seconds between refreshes with --watch
        #[arg(long, default_value_t = 2, value_name = "SECONDS")]
        interval: u64,
    },
    /// Health check; exit 0 healthy, 3 degraded, 1 unreachable
    Health,
    /// Sync progress (useful during initial sync)
    SyncStatus,
    /// server_info, formatted (use --raw or --json for the full response)
    ServerInfo {
        /// Print the RPC response as JSON
        #[arg(long)]
        raw: bool,
        /// Include performance counters
        #[arg(long)]
        counters: bool,
    },
    /// server_state, formatted
    ServerState {
        #[arg(long)]
        raw: bool,
    },
    /// Connected peers
    Peers {
        /// Show at most N peers
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Current transaction cost and queue
    Fee,
    /// Trusted validators and validator lists
    Validators {
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// This node's validator identity (validators only)
    ValidatorInfo,
    /// Status of the configured validator list sites
    ValidatorListSites,
    /// Node keys in the current UNL
    UnlList,
    /// Consensus state
    ConsensusInfo,
    /// Ledger and object acquisition state
    FetchInfo {
        /// Clear the fetch state
        #[arg(long)]
        clear: bool,
    },
    /// Object counts and cache statistics
    GetCounts {
        /// Only show object types with at least N instances
        #[arg(long, value_name = "N")]
        min_count: Option<u32>,
    },
    /// Node store size and read/write statistics
    DbStats,
    /// Transaction relay reduction state
    TxReduceRelay,
    /// Show the node log file ([debug_logfile] in the config)
    Logs {
        /// Keep printing new lines
        #[arg(long, short)]
        follow: bool,
        /// Number of lines to show first
        #[arg(long, short = 'n', default_value_t = 100, value_name = "N")]
        lines: usize,
    },

    // ── Ledger and transactions ─────────────────────────────────────────
    /// A ledger: sequence, hash, validated, current or closed
    Ledger {
        /// Ledger to show [default: validated]
        ledger: Option<String>,
        /// List the transactions in the ledger
        #[arg(long)]
        transactions: bool,
    },
    /// The latest closed ledger
    LedgerClosed,
    /// The current open ledger index
    LedgerCurrent,
    /// The header of a ledger
    LedgerHeader {
        /// Ledger sequence or hash [default: validated]
        ledger: Option<String>,
    },
    /// One ledger object, by index or by selector
    LedgerEntry(LedgerEntryArgs),
    /// Close the current ledger (standalone mode only)
    LedgerAccept,
    /// Ask the network for a ledger by sequence or hash
    LedgerRequest {
        /// Ledger sequence or hash
        ledger: String,
    },
    /// A transaction by hash or CTID
    Tx {
        /// Transaction hash or CTID
        id: String,
        /// Return the binary form
        #[arg(long)]
        binary: bool,
    },
    /// Submit a signed transaction blob (or sign-and-submit on this machine)
    Submit(SubmitArgs),
    /// Sign a transaction with a secret (only on this machine)
    Sign(SignArgs),
    /// Run a transaction against the open ledger without submitting it
    Simulate {
        /// Transaction as JSON or a hex blob
        tx: String,
        /// Return binary metadata
        #[arg(long)]
        binary: bool,
    },
    /// Generate a new key pair and account address
    WalletPropose {
        /// Key type
        #[arg(long, value_enum)]
        key_type: Option<KeyType>,
        /// Derive the keys from this passphrase instead of a random seed
        #[arg(long)]
        passphrase: Option<String>,
    },

    // ── Accounts and DEX ────────────────────────────────────────────────
    /// Account information; `quaxar account <address>` shows the summary
    #[command(args_conflicts_with_subcommands = true)]
    Account {
        #[command(subcommand)]
        action: Option<AccountAction>,
        /// Account address (r...)
        address: Option<String>,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Offers in an order book, e.g. `book-offers XRP USD/rIssuer`
    BookOffers {
        /// Currency the taker receives: XRP or CUR/issuer
        taker_gets: String,
        /// Currency the taker pays: XRP or CUR/issuer
        taker_pays: String,
        /// Account viewing the book (affects funding)
        #[arg(long)]
        taker: Option<String>,
        #[arg(long, value_name = "N")]
        limit: Option<u32>,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// An AMM pool by its two assets, e.g. `amm-info XRP USD/rIssuer`
    AmmInfo {
        /// First asset: XRP or CUR/issuer
        asset: Option<String>,
        /// Second asset: XRP or CUR/issuer
        asset2: Option<String>,
        /// Look up by the AMM account instead
        #[arg(long, conflicts_with_all = ["asset", "asset2"])]
        amm_account: Option<String>,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Obligations and balances of an issuing account
    GatewayBalances {
        /// Issuing account
        account: String,
        /// Operational addresses to exclude (repeatable)
        #[arg(long)]
        hotwallet: Vec<String>,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Whether an account may send to another (DepositAuth)
    DepositAuthorized {
        /// Sending account
        source: String,
        /// Receiving account
        destination: String,
        /// Credential ledger entry IDs (repeatable)
        #[arg(long = "credential")]
        credentials: Vec<String>,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Check an account's NoRipple and DefaultRipple settings
    NorippleCheck {
        account: String,
        /// Expected role of the account
        #[arg(long, value_enum, default_value_t = RippleRole::User)]
        role: RippleRole,
        /// Include suggested fix-up transactions
        #[arg(long)]
        transactions: bool,
        #[arg(long, value_name = "N")]
        limit: Option<u32>,
        #[command(flatten)]
        ledger: LedgerArg,
    },

    // ── Administration ──────────────────────────────────────────────────
    /// List amendments, show one, or vote (see `amendments vote --help`)
    Amendments {
        #[command(subcommand)]
        action: Option<AmendmentsAction>,
        /// Show at most N amendments
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Get or set log levels at runtime
    LogLevel {
        /// New level: trace, debug, info, warn, error
        level: Option<String>,
        /// Only change this partition
        #[arg(long)]
        partition: Option<String>,
    },
    /// Reopen the log file (after an external rotation)
    LogRotate,
    /// Get or set the online-delete limit (advisory_delete)
    CanDelete {
        /// Ledger sequence or hash, or now / always / never
        value: Option<String>,
    },
    /// Connect to a peer
    Connect {
        /// Peer address: ip, ip:port
        address: String,
        /// Peer port, when not part of the address
        port: Option<u16>,
    },
    /// Peers that may always connect: add, del, list
    PeerReservations {
        #[command(subcommand)]
        action: PeerReservationsAction,
    },
    /// The manifest for a validator public key
    Manifest {
        /// Validator master or ephemeral public key (n...)
        public_key: String,
    },
    /// Stop the node gracefully
    Stop,

    // ── Public URL ──────────────────────────────────────────────────────
    /// Public URL (<name>.quaxar.xyz) for this node's API: status, start, stop, login
    PublicUrl {
        #[command(subcommand)]
        action: Option<PublicUrlAction>,
    },
    /// Sign in with Google to link this node (same as `public-url login`)
    Login(LoginArgs),

    // ── Tools ───────────────────────────────────────────────────────────
    /// Check a config file without starting the node
    #[command(name = "config")]
    ConfigCheck,
    /// Pre-flight checks: config, RPC port, disk, DNS, node reachable
    Doctor,
    /// Version, git commit and build information
    Version,
    /// Local hashing, signing and JSON benchmarks
    Benchmark,
    /// Validator key management
    ValidatorKeys {
        #[command(subcommand)]
        action: ValidatorKeysAction,
    },
    /// Raw RPC call: quaxar rpc <method> ['{"json":"params"}']
    Rpc {
        /// RPC method name, for example server_info or can_delete
        method: String,
        /// JSON params object, or JSON array for multi-param JSON-RPC calls
        params: Option<String>,
        /// Print compact JSON instead of pretty JSON
        #[arg(long)]
        raw: bool,
    },
    /// Check that the RPC server answers
    Ping,
    /// 256 random bits from the node
    Random,
    /// The binary-format definitions (fields, types, transaction types)
    ServerDefinitions,
    /// Shell completion script: bash, zsh, fish, powershell, elvish
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Interactive shell with completion and history
    #[command(name = "cli")]
    Cli,
    /// Start the node; `quaxar run --help` lists the startup flags
    #[command(disable_help_flag = true)]
    Run {
        /// Startup flags, e.g. --conf quaxar.cfg --start
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    // ── Snapshots ───────────────────────────────────────────────────────
    /// Export a snapshot of the node store to a file
    #[command(name = "export-snapshot")]
    ExportSnapshot {
        /// Output file path for the snapshot
        #[arg(long, short)]
        output: String,
    },
    /// Load a snapshot file into the node store
    #[command(name = "load-snapshot")]
    LoadSnapshot {
        /// Input snapshot file path
        #[arg(long, short)]
        input: String,
        /// Ed25519 public key (n...) whose `<input>.sig` signature is
        /// accepted. Repeat for several keys. Implies a signature check.
        #[arg(long = "trusted-key")]
        trusted_keys: Vec<String>,
        /// Refuse to load without a valid signature by a trusted key
        #[arg(long)]
        require_signature: bool,
        /// JSON-RPC URL (e.g. https://s2.ripple.com:51234) that must report
        /// the snapshot's ledger as validated with the same hash
        #[arg(long)]
        check_ledger: Option<String>,
    },
    /// Sign a snapshot file: writes `<input>.sig`
    #[command(name = "sign-snapshot")]
    SignSnapshot {
        /// Snapshot file path
        #[arg(long, short)]
        input: String,
        /// Key file written by `snapshot-keygen`
        #[arg(long)]
        key_file: String,
    },
    /// Create an Ed25519 key for signing snapshots
    #[command(name = "snapshot-keygen")]
    SnapshotKeygen {
        /// Where to write the key file (created with mode 0600; never overwritten)
        #[arg(long)]
        output: String,
    },
}

/// `--ledger` selector shared by account and DEX commands.
#[derive(Args, Debug, Clone, Default)]
pub struct LedgerArg {
    /// Ledger: sequence, hash, validated, current or closed [default: node's choice]
    #[arg(long, value_name = "LEDGER")]
    pub ledger: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct PageArgs {
    /// Return at most N items per page
    #[arg(long, value_name = "N")]
    pub limit: Option<u32>,
    /// Continue from the marker of a previous page
    #[arg(long)]
    pub marker: Option<String>,
    #[command(flatten)]
    pub ledger: LedgerArg,
}

#[derive(Subcommand, Debug)]
pub enum AccountAction {
    /// Balance, sequence, flags, owner count
    Info {
        address: String,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Trust lines
    Lines {
        address: String,
        /// Only lines with this counterparty
        #[arg(long)]
        peer: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Open offers
    Offers {
        address: String,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Ledger objects owned by the account
    Objects {
        address: String,
        /// Only objects of this type (e.g. offer, state, check, escrow)
        #[arg(long = "type")]
        object_type: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// NFTs
    Nfts {
        address: String,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Payment channels
    Channels {
        address: String,
        /// Only channels to this destination
        #[arg(long)]
        destination: Option<String>,
        #[command(flatten)]
        page: PageArgs,
    },
    /// Currencies the account can send and receive
    Currencies {
        address: String,
        #[command(flatten)]
        ledger: LedgerArg,
    },
    /// Transaction history
    Tx {
        address: String,
        /// Earliest ledger (-1 = earliest available)
        #[arg(long, allow_hyphen_values = true, value_name = "SEQ")]
        ledger_min: Option<i64>,
        /// Latest ledger (-1 = latest validated)
        #[arg(long, allow_hyphen_values = true, value_name = "SEQ")]
        ledger_max: Option<i64>,
        /// Oldest first
        #[arg(long)]
        forward: bool,
        #[command(flatten)]
        page: PageArgs,
    },
}

#[derive(Subcommand, Debug)]
pub enum AmendmentsAction {
    /// List every amendment (the default)
    List,
    /// One amendment in detail
    Show {
        /// Amendment name (e.g. AMM) or 64-hex ID
        amendment: String,
    },
    /// Vote for (accept) or against (reject) an amendment on this node.
    ///
    /// Only a validator's vote counts. The vote is saved in wallet.db and
    /// survives restarts; it overrides [amendments] / [veto_amendments] in
    /// the config, which are only read the first time.
    Vote {
        /// Amendment name (e.g. AMM) or 64-hex ID
        amendment: String,
        /// accept or reject
        #[arg(value_enum)]
        decision: VoteDecision,
    },
}

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub enum PublicUrlAction {
    /// State, URL, name, key fingerprint, login and traffic (the default)
    Status,
    /// Connect to the relay and serve the public URL; prints it once online
    Start {
        /// Claim this name (needs `quaxar public-url login`); default: the
        /// configured name, else the one this node owns, else a random one
        #[arg(long)]
        name: Option<String>,
    },
    /// Disconnect; the name stays reserved for this node
    Stop,
    /// Free the name at the relay so anyone can claim it
    Release {
        /// Do not ask for confirmation
        #[arg(long, short)]
        yes: bool,
    },
    /// Sign in with Google and link this node to a quaxar account
    Login(LoginArgs),
    /// Unlink this node from its quaxar account
    Logout,
}

#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginArgs {
    /// Print the sign-in URL without opening a browser
    #[arg(long)]
    pub no_browser: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum VoteDecision {
    Accept,
    Reject,
}

#[derive(Subcommand, Debug)]
pub enum PeerReservationsAction {
    /// Reserve a slot for a peer's node public key
    Add {
        public_key: String,
        description: Option<String>,
    },
    /// Remove a reservation
    Del { public_key: String },
    /// List reservations
    List,
}

#[derive(Args, Debug)]
pub struct LedgerEntryArgs {
    /// Object ID (64 hex)
    #[arg(long, value_name = "HEX")]
    pub index: Option<String>,
    /// AccountRoot of this address
    #[arg(long, value_name = "ADDRESS")]
    pub account_root: Option<String>,
    /// Offer: owner address and sequence
    #[arg(long, num_args = 2, value_names = ["ADDRESS", "SEQ"])]
    pub offer: Option<Vec<String>>,
    /// Trust line: two addresses and a currency
    #[arg(long, num_args = 3, value_names = ["ADDRESS", "ADDRESS2", "CURRENCY"])]
    pub ripple_state: Option<Vec<String>>,
    /// Owner directory root of this address
    #[arg(long, value_name = "ADDRESS")]
    pub directory: Option<String>,
    /// Return the binary form
    #[arg(long)]
    pub binary: bool,
    #[command(flatten)]
    pub ledger: LedgerArg,
}

#[derive(Args, Debug)]
pub struct SubmitArgs {
    /// Signed transaction blob (hex)
    #[arg(required_unless_present = "tx_json")]
    pub tx_blob: Option<String>,
    /// Unsigned transaction JSON to sign and submit (needs --secret)
    #[arg(long, conflicts_with = "tx_blob", requires = "secret")]
    pub tx_json: Option<String>,
    /// Secret or seed for --tx-json; only sent to a node on this machine
    #[arg(long)]
    pub secret: Option<String>,
    /// Do not queue or retry: fail if not applied now
    #[arg(long)]
    pub fail_hard: bool,
}

#[derive(Args, Debug)]
pub struct SignArgs {
    /// Transaction JSON
    #[arg(long)]
    pub tx_json: String,
    /// Secret or seed; only sent to a node on this machine
    #[arg(long)]
    pub secret: String,
    /// Do not look up Sequence or Fee from the ledger
    #[arg(long)]
    pub offline: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum KeyType {
    Secp256k1,
    Ed25519,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum RippleRole {
    Gateway,
    User,
}

#[derive(Subcommand, Debug)]
pub enum ValidatorKeysAction {
    /// Generate a new validator keypair
    Generate,
    /// Create a validator token (manifest)
    CreateToken {
        /// Master secret hex (reads from validator-keys.json if omitted)
        #[arg(long)]
        secret: Option<String>,
    },
    /// Sign data with the validator master key
    Sign {
        /// Data to sign
        data: String,
    },
    /// Create a revocation manifest
    Revoke,
    /// Show validator public key and creation date
    Show,
    /// Associate a domain with the validator key: issues a new token whose
    /// manifest carries the domain and prints the TOML attestation
    SetDomain {
        /// Domain serving /.well-known/xrp-ledger.toml (empty string clears it)
        domain: String,
    },
    /// Print the xrp-ledger.toml attestation for the configured domain
    AttestDomain,
}

// ─── Help layout ─────────────────────────────────────────────────────────────

/// Help sections and the commands in each, in display order. Every visible
/// subcommand must be listed (checked by a test).
pub const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Node",
        &[
            "status",
            "health",
            "sync-status",
            "server-info",
            "server-state",
            "peers",
            "fee",
            "validators",
            "validator-info",
            "validator-list-sites",
            "unl-list",
            "consensus-info",
            "fetch-info",
            "get-counts",
            "db-stats",
            "tx-reduce-relay",
            "logs",
        ],
    ),
    (
        "Ledger and transactions",
        &[
            "ledger",
            "ledger-closed",
            "ledger-current",
            "ledger-header",
            "ledger-entry",
            "ledger-accept",
            "ledger-request",
            "tx",
            "submit",
            "sign",
            "simulate",
            "wallet-propose",
        ],
    ),
    (
        "Accounts and DEX",
        &[
            "account",
            "book-offers",
            "amm-info",
            "gateway-balances",
            "deposit-authorized",
            "noripple-check",
        ],
    ),
    (
        "Administration",
        &[
            "amendments",
            "log-level",
            "log-rotate",
            "can-delete",
            "connect",
            "peer-reservations",
            "manifest",
            "stop",
        ],
    ),
    ("Public URL", &["public-url", "login"]),
    (
        "Snapshots",
        &[
            "export-snapshot",
            "load-snapshot",
            "sign-snapshot",
            "snapshot-keygen",
        ],
    ),
    (
        "Tools",
        &[
            "config",
            "doctor",
            "version",
            "benchmark",
            "validator-keys",
            "rpc",
            "ping",
            "random",
            "server-definitions",
            "completions",
            "cli",
            "run",
        ],
    ),
];

fn grouped_help(command: &clap::Command) -> String {
    let mut out = String::new();
    let width = command
        .get_subcommands()
        .map(|sub| sub.get_name().len())
        .max()
        .unwrap_or(0)
        + 2;
    for (title, names) in COMMAND_GROUPS {
        out.push_str(&format!("{title}:\n"));
        for name in *names {
            if let Some(sub) = command.find_subcommand(name) {
                let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
                out.push_str(&format!("  {name:<width$}{about}\n"));
            }
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// The clap command with the grouped help layout. Use this (not
/// `Cli::command()`) for parsing so `--help` shows the groups.
pub fn cli_command() -> clap::Command {
    let command = Cli::command();
    let groups = grouped_help(&command);
    command.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}\n\nOptions:\n{{options}}{{after-help}}"
    ))
}

/// Parse arguments (including the program name) into [`Cli`].
pub fn parse_from<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = cli_command().try_get_matches_from(args)?;
    Cli::from_arg_matches(&matches)
}

/// Every visible subcommand name, in help order (for suggestions and the
/// interactive shell), with its one-line description.
pub fn command_names() -> Vec<(String, String)> {
    let command = Cli::command();
    let mut names = Vec::new();
    for (_, group) in COMMAND_GROUPS {
        for name in *group {
            if let Some(sub) = command.find_subcommand(name) {
                names.push((
                    (*name).to_owned(),
                    sub.get_about().map(ToString::to_string).unwrap_or_default(),
                ));
            }
        }
    }
    names
}

// ─── Execution ───────────────────────────────────────────────────────────────

/// What a command needs to run.
pub struct Context<'a> {
    pub rpc: Rpc,
    /// Resolved config file, when one was given or found.
    pub conf: Option<std::path::PathBuf>,
    /// Runs one command line (without the program name) for the
    /// interactive shell; provided by `quaxar-main`.
    pub run_line: Option<&'a dyn Fn(&[String]) -> u8>,
}

/// Print an error (or its JSON in `--json` mode) and return [`EXIT_FAILURE`].
pub fn report(error: &CliError) -> u8 {
    if ui::json_mode() {
        ui::print_json(&error.json);
    } else {
        ui::error(&error.message, error.hint.as_deref());
    }
    EXIT_FAILURE
}

/// Show a result: JSON in `--json` mode, else `render`. Errors are reported.
pub fn show(
    result: Result<serde_json::Value, CliError>,
    render: impl FnOnce(&serde_json::Value),
) -> u8 {
    match result {
        Ok(value) => {
            if ui::json_mode() {
                ui::print_json(&value);
            } else {
                render(&value);
            }
            EXIT_OK
        }
        Err(error) => report(&error),
    }
}

/// Call an RPC method with a spinner.
pub fn call(
    rpc: &Rpc,
    method: &str,
    params: serde_json::Value,
    waiting: &str,
) -> Result<serde_json::Value, CliError> {
    let _spinner = ui::Spinner::new(waiting);
    rpc.call(method, params)
}

/// Run every command except the snapshot commands and `run`, which need
/// `quaxar-main`. Returns the process exit code.
pub fn execute(command: Command, ctx: &Context<'_>) -> u8 {
    let rpc = &ctx.rpc;
    match command {
        Command::Status { watch, interval } => node::status(rpc, watch, interval),
        Command::Health => node::health(rpc),
        Command::SyncStatus => node::sync_status(rpc),
        Command::ServerInfo { raw, counters } => {
            node::server_info(rpc, "server_info", raw, counters)
        }
        Command::ServerState { raw } => node::server_info(rpc, "server_state", raw, false),
        Command::Peers { limit } => node::peers(rpc, limit),
        Command::Fee => node::fee(rpc),
        Command::Validators { limit } => node::validators(rpc, limit),
        Command::ValidatorInfo => {
            node::generic(rpc, "validator_info", serde_json::json!({}), "Validator")
        }
        Command::ValidatorListSites => node::validator_list_sites(rpc),
        Command::UnlList => node::unl_list(rpc),
        Command::ConsensusInfo => {
            node::generic(rpc, "consensus_info", serde_json::json!({}), "Consensus")
        }
        Command::FetchInfo { clear } => {
            let params = if clear {
                serde_json::json!({"clear": true})
            } else {
                serde_json::json!({})
            };
            node::generic(rpc, "fetch_info", params, "Fetch info")
        }
        Command::GetCounts { min_count } => node::get_counts(rpc, min_count),
        Command::DbStats => db_stats::run(rpc, ctx.conf.as_deref()),
        Command::TxReduceRelay => node::generic(
            rpc,
            "tx_reduce_relay",
            serde_json::json!({}),
            "Transaction relay reduction",
        ),
        Command::Logs { follow, lines } => logs::run(ctx.conf.as_deref(), follow, lines),
        Command::Ledger {
            ledger,
            transactions,
        } => ledger::ledger(rpc, ledger.as_deref(), transactions),
        Command::LedgerClosed => ledger::ledger_closed(rpc),
        Command::LedgerCurrent => ledger::ledger_current(rpc),
        Command::LedgerHeader { ledger } => ledger::ledger_header(rpc, ledger.as_deref()),
        Command::LedgerEntry(args) => ledger::ledger_entry(rpc, &args),
        Command::LedgerAccept => ledger::ledger_accept(rpc),
        Command::LedgerRequest { ledger } => ledger::ledger_request(rpc, &ledger),
        Command::Tx { id, binary } => tx::tx(rpc, &id, binary),
        Command::Submit(args) => tx::submit(rpc, &args),
        Command::Sign(args) => tx::sign(rpc, &args),
        Command::Simulate { tx, binary } => tx::simulate(rpc, &tx, binary),
        Command::WalletPropose {
            key_type,
            passphrase,
        } => tx::wallet_propose(rpc, key_type, passphrase.as_deref()),
        Command::Account {
            action,
            address,
            ledger,
        } => match (action, address) {
            (Some(action), _) => account::run(rpc, action),
            (None, Some(address)) => account::run(rpc, AccountAction::Info { address, ledger }),
            (None, None) => {
                report(&CliError::usage(
                    "an address is required: `quaxar account <address>` or `quaxar account lines <address>`",
                ));
                EXIT_USAGE
            }
        },
        Command::BookOffers {
            taker_gets,
            taker_pays,
            taker,
            limit,
            ledger,
        } => dex::book_offers(
            rpc,
            &taker_gets,
            &taker_pays,
            taker.as_deref(),
            limit,
            &ledger,
        ),
        Command::AmmInfo {
            asset,
            asset2,
            amm_account,
            ledger,
        } => dex::amm_info(
            rpc,
            asset.as_deref(),
            asset2.as_deref(),
            amm_account.as_deref(),
            &ledger,
        ),
        Command::GatewayBalances {
            account,
            hotwallet,
            ledger,
        } => dex::gateway_balances(rpc, &account, &hotwallet, &ledger),
        Command::DepositAuthorized {
            source,
            destination,
            credentials,
            ledger,
        } => dex::deposit_authorized(rpc, &source, &destination, &credentials, &ledger),
        Command::NorippleCheck {
            account,
            role,
            transactions,
            limit,
            ledger,
        } => dex::noripple_check(rpc, &account, role, transactions, limit, &ledger),
        Command::Amendments { action, limit } => amendments::run(rpc, action, limit),
        Command::LogLevel { level, partition } => {
            admin::log_level(rpc, level.as_deref(), partition.as_deref())
        }
        Command::LogRotate => admin::log_rotate(rpc),
        Command::CanDelete { value } => admin::can_delete(rpc, value.as_deref()),
        Command::Connect { address, port } => admin::connect(rpc, &address, port),
        Command::PeerReservations { action } => admin::peer_reservations(rpc, action),
        Command::Manifest { public_key } => admin::manifest(rpc, &public_key),
        Command::Stop => admin::stop(rpc),
        Command::PublicUrl { action } => match action.unwrap_or(PublicUrlAction::Status) {
            PublicUrlAction::Status => public_url::status(rpc),
            PublicUrlAction::Start { name } => public_url::start(rpc, name.as_deref()),
            PublicUrlAction::Stop => public_url::stop(rpc),
            PublicUrlAction::Release { yes } => public_url::release(rpc, yes),
            PublicUrlAction::Login(args) => public_url::login(rpc, args.no_browser),
            PublicUrlAction::Logout => public_url::logout(rpc),
        },
        Command::Login(args) => public_url::login(rpc, args.no_browser),
        Command::ConfigCheck => config_check::run(ctx.conf.as_deref()),
        Command::Doctor => doctor::run(rpc, ctx.conf.as_deref()),
        Command::Version => version::run(),
        Command::Benchmark => benchmark::run(),
        Command::ValidatorKeys { action } => validator_keys::run(action),
        Command::Rpc {
            method,
            params,
            raw,
        } => rpc_cmd::run(rpc, &method, params.as_deref(), raw),
        Command::Ping => node::ping(rpc),
        Command::Random => node::random(rpc),
        Command::ServerDefinitions => rpc_cmd::run(rpc, "server_definitions", None, false),
        Command::Completions { shell } => {
            let mut command = cli_command();
            clap_complete::generate(shell, &mut command, "quaxar", &mut std::io::stdout());
            EXIT_OK
        }
        Command::Cli => interactive::run(ctx),
        Command::Run { .. }
        | Command::ExportSnapshot { .. }
        | Command::LoadSnapshot { .. }
        | Command::SignSnapshot { .. }
        | Command::SnapshotKeygen { .. } => report(&CliError::new(
            "this command is handled by the quaxar binary",
        )),
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
