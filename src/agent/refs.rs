use crate::agent::address::HitContext;
use crate::agent::diagnostic::{AgentError, AgentErrorKind};
use crate::agent::transcript::{ANCHOR_PREFIX, validate_anchor};
use crate::error::{AppError, Result};
use crate::history::path::CanonicalDirectories;
use crate::history::provider::walk::Canonicaliser;
use crate::history::provider::{RecordedDirectory, RecordedSession, SessionProvider, SessionStub};
use crate::history::sqlite_cache::{Publication, SessionAddress};
use crate::history::{Conversation, SeenPaths, Source};
use crate::search::session_id_matches;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The prefix of a conversation's handle, `ch_1234abcd5678`.
const HANDLE_PREFIX: &str = "ch_";
const MIN_EMITTED_DIGEST_HEX_LEN: usize = 12;
const PROJECT_DIGEST_HEX_LEN: usize = 16;
const MIN_PREFIX_HEX_LEN: usize = 8;
const DIGEST_HEX_LEN: usize = 32;
const FNV_OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
const FNV_PRIME: u128 = 0x0000000001000000000000000000013b;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentConversationRef {
    uuid: String,
    digest_hex: String,
    emitted_digest_hex_len: usize,
}

/// A conversation argument, by the form it was given in.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ConversationRefInput {
    /// A `ch_` handle: a prefix of a session's reference digest.
    Handle(String),
    Path(PathBuf),
    /// A session ID; a bare file name when no session ID matches.
    IdOrFileName(String),
}

impl AgentConversationRef {
    /// The reference whose digest is computed from `parts`, in order,
    /// naming the session `uuid`.
    pub fn from_digest_of(parts: &[&str], uuid: String) -> Self {
        let digest = digest_parts(parts.iter().copied());
        Self {
            uuid,
            digest_hex: format!("{digest:032x}"),
            emitted_digest_hex_len: MIN_EMITTED_DIGEST_HEX_LEN,
        }
    }

    /// A Claude session's reference, for tests.
    #[cfg(test)]
    pub fn from_parts(project_dir_name: &str, session_filename: &str) -> Self {
        AgentConversationKey::new(
            project_dir_name,
            session_filename,
            PathBuf::from(session_filename),
        )
        .conversation_ref()
    }

    fn with_emitted_digest_hex_len(mut self, len: usize) -> Self {
        self.emitted_digest_hex_len = len;
        self
    }

    pub fn canonical(&self) -> String {
        format!("ch_{}", &self.digest_hex[..self.emitted_digest_hex_len])
    }

    pub fn full_ref(&self) -> String {
        format!("ch_{}", self.digest_hex)
    }

    /// The whole digest a handle is a prefix of, in hex.
    pub(crate) fn digest_hex(&self) -> &str {
        &self.digest_hex
    }

    pub fn uuid(&self) -> String {
        self.uuid.clone()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentConversationKey {
    pub source: Source,
    pub project_dir_name: String,
    pub session_filename: String,
    pub session_id: String,
    pub path: PathBuf,
    /// The session's address in the session cache. The commands read the
    /// session through it.
    pub address: SessionAddress,
    /// The sub-agent transcripts the session's row was built from, spliced
    /// into the transcript the key loads. Not part of the reference digest.
    pub subagents: Vec<PathBuf>,
    /// The key's row's publication of its copy at `address`: the row's own,
    /// or for a key made from a discovery stub, unpublished with the
    /// sub-agent transcripts discovery found.
    pub publication: Publication,
    /// The transcript's size as discovery found it, the session's and its
    /// sub-agents' together: their files' bytes, or for OpenCode the bytes of
    /// the session's rows. `None` when the row carries no fingerprint.
    pub transcript_bytes: Option<u64>,
}

impl AgentConversationKey {
    /// A Claude session's key, for tests.
    #[cfg(test)]
    pub fn new(
        project_dir_name: impl Into<String>,
        session_filename: impl Into<String>,
        path: PathBuf,
    ) -> Self {
        let session_filename = session_filename.into();
        Self {
            source: crate::history::Source::Claude,
            session_id: session_filename.trim_suffix(".jsonl").to_owned(),
            project_dir_name: project_dir_name.into(),
            session_filename,
            address: Self::address_for_test(Source::Claude, &path),
            path,
            subagents: Vec::new(),
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            transcript_bytes: None,
        }
    }

    /// An address for the session file at `path`, with the file's directory
    /// as its root, canonicalised by the file system.
    #[cfg(test)]
    pub(crate) fn address_for_test(source: Source, path: &Path) -> SessionAddress {
        SessionAddress::new(
            source.provider().storage().cache(),
            source,
            crate::history::sqlite_cache::SessionRoots::of_system(
                &crate::history::provider::SessionRoot::new(path.parent().unwrap_or(path)),
            ),
            path.to_string_lossy().into_owned(),
        )
    }

    /// The key of `conversation`, its recorded directory canonicalised
    /// through `directories`.
    pub fn from_conversation(
        conversation: &Conversation,
        directories: &CanonicalDirectories,
    ) -> Result<Self> {
        let project_dir_name = conversation
            .source
            .provider()
            .ref_project(
                &conversation.path,
                conversation
                    .project_path
                    .as_deref()
                    .or(conversation.cwd.as_deref())
                    .map(|directory| RecordedDirectory::new(directory, directories)),
            )
            .ok_or_else(|| {
                AppError::ConfigError(format!(
                    "{} conversation has no project",
                    conversation.source.label()
                ))
            })?;
        let session_filename = conversation
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                AppError::ConfigError("conversation path has no session filename".to_string())
            })?
            .to_string();
        let address = conversation.cache_address.clone().ok_or_else(|| {
            AppError::ConfigError(format!(
                "{} is not a listed session of the session cache",
                conversation.path.display()
            ))
        })?;
        Ok(Self {
            source: conversation.source,
            project_dir_name,
            session_filename,
            session_id: conversation.session_id.clone(),
            path: conversation.path.clone(),
            address,
            subagents: conversation.subagents.clone(),
            publication: conversation.publication.clone(),
            transcript_bytes: conversation
                .fingerprint
                .map(|fingerprint| fingerprint.file_size),
        })
    }

    pub fn conversation_ref(&self) -> AgentConversationRef {
        self.source.provider().conversation_ref(self)
    }

    pub fn project_id(&self) -> String {
        let namespace = self.source.provider().ref_namespaces().project;
        let identity = format!("{namespace}\0{}", self.project_dir_name);
        format!(
            "pr_{}",
            &blake3::hash(identity.as_bytes()).to_hex()[..PROJECT_DIGEST_HEX_LEN]
        )
    }
}

/// The key for the session at `stub`, kept at `address`, from the directory
/// and session ID a load recorded of it, unless its path names its key. The
/// recorded directory is canonicalised through `directories`.
pub(crate) fn loaded_session_key(
    provider: &dyn SessionProvider,
    stub: &SessionStub,
    recorded: Option<&RecordedSession>,
    directories: &CanonicalDirectories,
    address: SessionAddress,
) -> Option<AgentConversationKey> {
    let recorded = recorded.filter(|_| !is_keyed_by_path(provider, &stub.locator));
    session_key(provider, stub, recorded, directories, address)
}

/// True when the path at `locator` names both the session ID and its
/// reference project. The key of such a session comes from its path alone.
pub(crate) fn is_keyed_by_path(provider: &dyn SessionProvider, locator: &Path) -> bool {
    provider.session_id_in_locator(locator).is_some()
        && provider.ref_project(locator, None).is_some()
}

/// The key of the session at `address`, built from the recorded identity or,
/// without one, from the path, so that search coverage can report a session
/// it couldn't read as skipped. `None` when neither identifies the session. The
/// recorded directory is canonicalised through `directories`.
pub(crate) fn session_key(
    provider: &dyn SessionProvider,
    stub: &SessionStub,
    recorded: Option<&RecordedSession>,
    directories: &CanonicalDirectories,
    address: SessionAddress,
) -> Option<AgentConversationKey> {
    let path = &stub.locator;
    let (project_dir, session_id) = match recorded {
        Some(recorded) => (recorded.project_dir.as_deref(), recorded.session_id.clone()),
        None => (None, provider.session_id_in_locator(path)?),
    };
    Some(AgentConversationKey {
        source: provider.source(),
        project_dir_name: provider.ref_project(
            path,
            project_dir.map(|directory| RecordedDirectory::new(directory, directories)),
        )?,
        session_filename: path.file_name()?.to_str()?.to_owned(),
        session_id,
        path: path.clone(),
        address,
        // Discovery's, not a cache entry's: the entry may predate a sub-agent
        // the next load will merge in.
        subagents: stub.subagents.clone(),
        publication: Publication::Unpublished {
            discovered: stub.subagents.clone(),
        },
        transcript_bytes: Some(stub.fingerprint.size),
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedConversation {
    pub key: AgentConversationKey,
    pub reference: AgentConversationRef,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct MessageRange {
    pub start: usize,
    pub end: usize,
}

impl MessageRange {
    pub fn single(message: usize) -> Self {
        Self {
            start: message,
            end: message,
        }
    }

    pub fn is_single(&self) -> bool {
        self.start == self.end
    }

    pub fn contains(&self, other: &MessageRange) -> bool {
        self.start <= other.start && self.end >= other.end
    }

    pub fn union(&self, other: &MessageRange) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// The thread a message is numbered in: the session's own messages, or a
/// sub-agent's, by its handle.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Thread {
    Parent,
    Subagent(usize),
}

impl Thread {
    /// `s3:` for sub-agent s3's messages; empty for the session's own.
    pub fn prefix(self) -> String {
        match self {
            Self::Parent => String::new(),
            Self::Subagent(handle) => format!("s{handle}:"),
        }
    }
}

/// Messages of one thread a ref names, by their numbers in that thread,
/// both ends included: `m5`, `m5..m9`, `m5..`, `s3:m2` or `s3:m2..m4`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ThreadRange {
    pub thread: Thread,
    pub first: usize,
    /// `None` for an open end, `m5..`: to the thread's last message.
    pub last: Option<usize>,
}

impl ThreadRange {
    /// `mN` or `sN:mK`.
    pub fn one(thread: Thread, number: usize) -> Self {
        Self::closed(thread, number, number)
    }

    /// `mA..mB` or `sN:mA..mB`; `mA` when `first` is `last`.
    pub fn closed(thread: Thread, first: usize, last: usize) -> Self {
        Self {
            thread,
            first,
            last: Some(last),
        }
    }

    /// `mA..` or `sN:mA..`: from `first` to the thread's last message.
    pub fn open(thread: Thread, first: usize) -> Self {
        Self {
            thread,
            first,
            last: None,
        }
    }

    /// True when the ref names one message: `mN`, `mN..mN` or `sN:mK`.
    pub fn names_one_message(&self) -> bool {
        self.last == Some(self.first)
    }
}

impl std::fmt::Display for ThreadRange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}m{}", self.thread.prefix(), self.first)?;
        match self.last {
            None => write!(formatter, ".."),
            Some(last) if last != self.first => write!(formatter, "..m{last}"),
            Some(_) => Ok(()),
        }
    }
}

/// Calls of one message a call's address names, by their numbers in the
/// message, both ends included: `.2` of `m7.2`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CallRange {
    pub first: usize,
    pub last: usize,
}

impl CallRange {
    /// Call `number` alone.
    pub fn one(number: usize) -> Self {
        Self {
            first: number,
            last: number,
        }
    }

    pub fn contains(self, number: usize) -> bool {
        (self.first..=self.last).contains(&number)
    }

    /// The last `count` calls of the range; the whole range when it names
    /// fewer.
    pub fn last_calls(self, count: usize) -> Self {
        Self {
            first: (self.last + 1).saturating_sub(count).max(self.first),
            last: self.last,
        }
    }

    /// The numbers of the calls, in order.
    pub fn numbers(self) -> std::ops::RangeInclusive<usize> {
        self.first..=self.last
    }
}

impl std::fmt::Display for CallRange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, ".{}", self.first)?;
        if self.last != self.first {
            write!(formatter, "..{}", self.last)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadRef {
    pub conversation: String,
    pub range: Option<ThreadRange>,
    /// `REF:sN`: the handle of the sub-agent to read alone.
    pub subagent: Option<usize>,
    /// `REF:mN.K`: the calls to read alone, in the message `range` names.
    pub call: Option<CallRange>,
    /// `REF:ma_…` or `--anchor`: the anchor of the message the ref names,
    /// until the command finds it in the transcript.
    pub anchor: Option<String>,
    /// The range the ref named, when `-B`, `-A` or `-C` widened `range`
    /// around it.
    pub widened_from: Option<ThreadRange>,
    /// The messages `-B`, `-A` and `-C` add around `call` and its results.
    pub context_around_calls: Option<HitContext>,
}

impl ReadRef {
    /// The ref naming `address` in `conversation`.
    fn at(conversation: String, address: Address) -> Self {
        let Address {
            range,
            subagent,
            call,
            anchor,
        } = address;
        Self {
            conversation,
            range,
            subagent,
            call,
            anchor,
            widened_from: None,
            context_around_calls: None,
        }
    }

    /// The ref with `context`'s messages of its thread around its message
    /// range, or around a call and its results. A whole session and a whole
    /// sub-agent stay as they are.
    pub fn widened(self, context: HitContext) -> Self {
        match self.range {
            Some(_) if self.call.is_some() => Self {
                context_around_calls: Some(context),
                ..self
            },
            Some(range) => Self {
                range: Some(context.around(range)),
                widened_from: Some(range),
                ..self
            },
            None => self,
        }
    }

    /// The ref naming the messages `range` of its conversation, such as the
    /// message its anchor names.
    pub fn of_messages(self, range: ThreadRange) -> Self {
        Self {
            range: Some(range),
            anchor: None,
            ..self
        }
    }

    /// The ref naming the message `anchor`, an `--anchor`, names. Fails when
    /// the ref names messages, a sub-agent or an anchor itself.
    pub fn with_anchor_flag(self, anchor: &str) -> Result<Self> {
        if self.range.is_some() || self.subagent.is_some() || self.anchor.is_some() {
            return Err(misplaced_anchor_flag());
        }
        validate_anchor(anchor)?;
        Ok(Self {
            anchor: Some(anchor.to_owned()),
            ..self
        })
    }

    /// The session the ref's conversation names among `keys`. A transcript
    /// path holding a `:` after its drive may end in a malformed part after
    /// the conversation, as `C:\s\x.jsonl:bad/s3` does: when the path is
    /// not found, the `not-found` detail also names the forms the command
    /// accepts there.
    pub fn resolve_conversation(
        &self,
        keys: &[AgentConversationKey],
        canonicaliser: &Arc<dyn Canonicaliser>,
    ) -> Result<ResolvedConversation> {
        resolve_conversation_ref(keys, &self.conversation, canonicaliser).map_err(|error| {
            match error {
                AppError::Agent(mut error)
                    if error.kind == AgentErrorKind::NotFound
                        && without_drive(&self.conversation).contains(':') =>
                {
                    error.detail = format!("{}; {REF_FORMS}", error.detail);
                    AppError::Agent(error)
                }
                error => error,
            }
        })
    }

    /// `m7..m9`, `m7.2`, `s3:m2`, `s3` or `ma_…`: the address after the
    /// conversation ref; `None` for a whole session.
    pub fn address(&self) -> Option<String> {
        if let Some(anchor) = &self.anchor {
            return Some(anchor.clone());
        }
        match (self.range, self.call, self.subagent) {
            (Some(range), Some(calls), _) => Some(format!("{range}{calls}")),
            (Some(range), None, _) => Some(range.to_string()),
            (None, _, Some(handle)) => Some(format!("s{handle}")),
            (None, _, None) => None,
        }
    }
}

/// The error for an `--anchor` beside anything but one ref naming a
/// conversation alone.
pub fn misplaced_anchor_flag() -> AppError {
    AppError::ConfigError(
        "--anchor requires exactly one conversation ref without an address after it".to_string(),
    )
}

/// `path` without a Windows drive, `C:`, at its start.
fn without_drive(path: &str) -> &str {
    if opens_with_drive(path) {
        &path[2..]
    } else {
        path
    }
}

/// True when `path` opens with a Windows drive: one letter, then `:`.
fn opens_with_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HitRef {
    pub conversation: Option<String>,
    pub range: ThreadRange,
}

/// The detail of the error for a part after the conversation ref that is
/// not a form `agent read`, `agent outline` and `agent within` accept.
const REF_FORMS: &str = "after the conversation ref, use mN, mA..mB, mA.., mN.K or mN.K..L for calls, an ma_ anchor, sN, or sN:mN, sN:mA..mB, sN:mA.., sN:mN.K, sN:mN.K..L for a sub-agent's messages";

/// An `agent read` ref: a conversation, then `:mN`, `:mA..mB`, `:mA..`,
/// `:mN.K`, `:mN.K..L`, `:ma_…`, `:sN`, or one of the message forms after
/// `:sN`.
#[cfg(test)]
pub fn parse_read_ref(input: &str) -> Result<ReadRef> {
    parse_ref(input)
}

/// The refs `agent read`'s `arguments` name, in order. An argument can list
/// refs joined by `,`, as `refs=` prints them. An address alone, such as
/// `m5` in `ch_…:m3,m5`, uses the conversation ref before it, in its
/// argument or the one before.
pub fn parse_read_refs(arguments: &[String]) -> Result<Vec<ReadRef>> {
    let mut refs: Vec<ReadRef> = Vec::new();
    for argument in arguments {
        let named = parse_argument(argument, refs.last())?;
        refs.extend(named);
    }
    Ok(refs)
}

/// An `agent outline` ref: the forms of an `agent read` ref. A list of refs
/// is `invalid-ref`.
pub fn parse_outline_ref(input: &str) -> Result<ReadRef> {
    parse_one_ref(input, "outline")
}

/// An `agent within` ref: the forms of an `agent read` ref. A list of refs
/// is `invalid-ref`.
pub fn parse_within_ref(input: &str) -> Result<ReadRef> {
    parse_one_ref(input, "within")
}

/// The one ref `input` names for `command`; a list of refs fails, naming
/// `agent read`.
fn parse_one_ref(input: &str, command: &str) -> Result<ReadRef> {
    match <[_; 1]>::try_from(parse_argument(input, None)?) {
        Ok([reference]) => Ok(reference),
        Err(_) => Err(AgentError::invalid_ref(
            input,
            format!("{command} covers one ref; read a list of refs with agent read {input}"),
        )
        .into()),
    }
}

/// The refs `argument` names after `previous`: the refs it lists, joined
/// by `,`, or the one ref it names whole. When neither parses, the error is
/// that of the first part that opens as an address and doesn't parse as
/// one, such as `m7.4..2` in `ch_…:m3,m7.4..2`.
fn parse_argument(argument: &str, previous: Option<&ReadRef>) -> Result<Vec<ReadRef>> {
    if let Some(listed) = listed_refs(argument, previous) {
        return Ok(listed);
    }
    match parse_ref_after(argument, parse_address(argument).ok(), previous) {
        Ok(reference) => Ok(vec![reference]),
        Err(whole) => Err(argument
            .split(',')
            .filter(|part| opens_as_address(part))
            .find_map(|part| parse_address(part).err())
            .unwrap_or(whole)),
    }
}

/// The ref `part` names: `address`, the address alone `part` parses as,
/// in the conversation of `previous`, or a ref of its own.
fn parse_ref_after(
    part: &str,
    address: Option<Address>,
    previous: Option<&ReadRef>,
) -> Result<ReadRef> {
    match (address, previous) {
        (Some(address), Some(previous)) => Ok(ReadRef::at(previous.conversation.clone(), address)),
        _ => parse_ref(part),
    }
}

/// The refs `argument` lists, joined by `,`, after `previous`; `None` for
/// an argument that isn't such a list. Each part is an address alone or a
/// ref of its own. A part that opens as an address and doesn't parse as one
/// isn't a ref: the argument isn't a list. A transcript path can contain
/// `,`: a list naming a path starts with it, and each part after it is an
/// address alone.
fn listed_refs(argument: &str, previous: Option<&ReadRef>) -> Option<Vec<ReadRef>> {
    let parts = argument
        .split(',')
        .map(|part| (part, parse_address(part).ok()))
        .collect::<Vec<_>>();
    if parts.len() < 2
        || parts
            .iter()
            .any(|(part, address)| address.is_none() && opens_as_address(part))
    {
        return None;
    }
    let names_a_path = |(part, address): &(&str, Option<Address>)| {
        address.is_none() && split_message_range(part).0.contains(['/', '\\'])
    };
    if parts.iter().any(names_a_path) && parts[1..].iter().any(|(_, address)| address.is_none()) {
        return None;
    }
    let mut refs: Vec<ReadRef> = Vec::new();
    for (part, address) in parts {
        let reference = parse_ref_after(part, address, refs.last().or(previous)).ok()?;
        refs.push(reference);
    }
    Some(refs)
}

/// True when `part` opens as an address alone: `m` or `s` and a digit, or
/// `ma_`.
fn opens_as_address(part: &str) -> bool {
    part.starts_with(ANCHOR_PREFIX)
        || part
            .strip_prefix(['m', 's'])
            .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
}

fn parse_ref(input: &str) -> Result<ReadRef> {
    let (conversation, part) = split_message_range(input);
    let address = part.map(parse_address).transpose()?.unwrap_or_default();
    validate_conversation_ref(conversation)?;
    Ok(ReadRef::at(conversation.to_owned(), address))
}

/// The messages, calls, sub-agent or anchor an address after the
/// conversation ref names.
#[derive(Default)]
struct Address {
    range: Option<ThreadRange>,
    subagent: Option<usize>,
    call: Option<CallRange>,
    anchor: Option<String>,
}

/// The address `part` names after the conversation ref: `mN`, `mA..mB`,
/// `mA..`, `mN.K`, `mN.K..L`, `ma_…`, `sN`, or one of the message forms
/// after `sN:`.
fn parse_address(part: &str) -> Result<Address> {
    if part.starts_with(ANCHOR_PREFIX) {
        validate_anchor(part)?;
        return Ok(Address {
            anchor: Some(part.to_owned()),
            ..Address::default()
        });
    }
    if !is_message_or_subagent_ref(part) {
        return Err(AgentError::invalid_ref(part, REF_FORMS).into());
    }
    let (thread, messages) = split_thread(part)?;
    let Some(messages) = messages else {
        return Ok(Address {
            subagent: Some(thread_handle(thread)),
            ..Address::default()
        });
    };
    match parse_call_address(messages) {
        Some((_, calls)) if calls.first > calls.last => {
            Err(AgentError::invalid_ref(part, "call range start must not be after end").into())
        }
        Some((message, calls)) => Ok(Address {
            range: Some(ThreadRange::one(thread, message)),
            call: Some(calls),
            ..Address::default()
        }),
        None => Ok(Address {
            range: Some(parse_thread_range(thread, messages)?),
            ..Address::default()
        }),
    }
}

/// The handle of a sub-agent's thread.
fn thread_handle(thread: Thread) -> usize {
    match thread {
        Thread::Subagent(handle) => handle,
        Thread::Parent => unreachable!("only `sN` names a thread without messages"),
    }
}

/// The thread a part after the conversation ref names and the messages
/// after it: `s3:m2..m4` is sub-agent s3's `m2..m4`, `s3` is s3 without
/// messages, and `m2..m4` is the session's own.
fn split_thread(part: &str) -> Result<(Thread, Option<&str>)> {
    if !part.starts_with('s') {
        return Ok((Thread::Parent, Some(part)));
    }
    let (handle, messages) = match part.split_once(':') {
        Some((handle, messages)) => (handle, Some(messages)),
        None => (part, None),
    };
    let handle = parse_subagent_handle(handle)?.expect("a part opening with `s` names a handle");
    Ok((Thread::Subagent(handle), messages))
}

/// `mN`, `mA..mB` or `mA..` of `thread`. The end of a sub-agent's range may
/// repeat its thread, `s3:m2..s3:m9`; a range across two threads is
/// `invalid-ref`.
fn parse_thread_range(thread: Thread, input: &str) -> Result<ThreadRange> {
    let mixed = || {
        AgentError::invalid_ref(
            input,
            "a range stays in one thread: use mA..mB or sN:mA..mB",
        )
    };
    let Some((start, end)) = input.split_once("..") else {
        if input.contains(':') {
            return Err(mixed().into());
        }
        return Ok(ThreadRange::one(thread, parse_message_number(input)?));
    };
    let end = match end.split_once(':') {
        Some((handle, end)) => match parse_subagent_handle(handle) {
            Ok(Some(handle)) if Thread::Subagent(handle) == thread => end,
            _ => return Err(mixed().into()),
        },
        None => end,
    };
    if start.contains(':') || end.contains(':') {
        return Err(mixed().into());
    }
    Ok(match parse_message_range(start, end)? {
        (first, Some(last)) => ThreadRange::closed(thread, first, last),
        (first, None) => ThreadRange::open(thread, first),
    })
}

/// The message number and the calls of a call's address, `m1006.15`, or of
/// a range of calls, `m1006.4..15`; `None` for any other text.
fn parse_call_address(part: &str) -> Option<(usize, CallRange)> {
    let (message, calls) = part.strip_prefix('m')?.split_once('.')?;
    let number = |digits: &str| {
        digits
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| digits.parse::<usize>().ok())
            .flatten()
            .filter(|&number| number > 0)
    };
    let calls = match calls.split_once("..") {
        Some((first, last)) => CallRange {
            first: number(first)?,
            last: number(last)?,
        },
        None => CallRange::one(number(calls)?),
    };
    Some((number(message)?, calls))
}

/// True for a part after the conversation ref that reads as a message ref,
/// well formed or not (`m7`, `m7..m9`, `..m5`, `1`, `m5..s3:m7`), or a
/// sub-agent ref (`s3`, `s3:m2`).
fn is_message_or_subagent_ref(part: &str) -> bool {
    part.starts_with('s')
        || part
            .chars()
            .all(|char| matches!(char, 'm' | 's' | '.' | ':') || char.is_ascii_digit())
}

/// The handle `sN` names; `None` for text that does not open with `s`.
fn parse_subagent_handle(input: &str) -> Result<Option<usize>> {
    let Some(number) = input.strip_prefix('s') else {
        return Ok(None);
    };
    match number.parse::<usize>() {
        Ok(handle) if handle > 0 && number.chars().all(|c| c.is_ascii_digit()) => Ok(Some(handle)),
        _ => Err(AgentError::invalid_ref(input, "invalid sub-agent ref; expected sN").into()),
    }
}

/// A `--hit`: `mN`, `mA..mB` or a sub-agent's `sN:mA..mB`, after a
/// conversation ref or alone.
pub fn parse_hit_ref(input: &str) -> Result<HitRef> {
    let names_a_thread = input
        .split_once(':')
        .is_some_and(|(handle, _)| matches!(parse_subagent_handle(handle), Ok(Some(_))));
    let (conversation, part) = match split_message_range(input) {
        (_, Some(_)) if names_a_thread => (None, input),
        (conversation, Some(part)) => {
            validate_conversation_ref(conversation)?;
            (Some(conversation.to_string()), part)
        }
        (part, None) => (None, part),
    };
    Ok(HitRef {
        conversation,
        range: parse_messages(part)?,
    })
}

/// The messages a part after the conversation ref names: `mN`, `mA..mB`,
/// `sN:mN` or `sN:mA..mB`.
pub fn parse_messages(part: &str) -> Result<ThreadRange> {
    match split_thread(part)? {
        (thread, Some(messages)) => parse_thread_range(thread, messages),
        (_, None) => Err(AgentError::invalid_ref(
            part,
            "name messages: mN, mA..mB, sN:mN or sN:mA..mB",
        )
        .into()),
    }
}

/// Split `input` into a conversation and the part after its first `:`, or
/// in a path, after the first `:` of its file name: a Windows drive's `:`
/// (`C:\…`) and a `:` in a directory name stay in the conversation. A path
/// followed by a part holding a separator reads as one path. A separator
/// after the first `:` marks a drive only after a single letter, so
/// `ch_1234abcd5678:/s3` splits there.
fn split_message_range(input: &str) -> (&str, Option<&str>) {
    const SEPARATORS: [char; 2] = ['/', '\\'];
    let Some(first_colon) = input.find(':') else {
        return (input, None);
    };
    let is_path = input[..first_colon].contains(SEPARATORS)
        || (opens_with_drive(input) && input[first_colon + 1..].starts_with(SEPARATORS));
    let name_start = match input.rfind(SEPARATORS) {
        Some(separator) if is_path => separator + 1,
        _ => 0,
    };
    match input[name_start..].find(':') {
        Some(colon) => {
            let colon = name_start + colon;
            (&input[..colon], Some(&input[colon + 1..]))
        }
        None => (input, None),
    }
}

/// The conversation a `--hit` names among the read's: its own, or the
/// read's one conversation for a bare hit. A bare hit over several
/// conversations is `invalid-ref`.
pub fn hit_conversation<'r>(
    read_refs: &'r [(ReadRef, ResolvedConversation)],
    hit_conversation: Option<&'r ResolvedConversation>,
) -> Result<&'r ResolvedConversation> {
    if let Some(hit_conversation) = hit_conversation {
        return Ok(hit_conversation);
    }
    let Some((_, first)) = read_refs.first() else {
        return Err(AgentError::invalid_ref("hit", "hit requires at least one read ref").into());
    };
    let first_ref = first.reference.full_ref();
    if read_refs
        .iter()
        .any(|(_, resolved)| resolved.reference.full_ref() != first_ref)
    {
        return Err(AgentError::invalid_ref(
            "hit",
            "bare hit is ambiguous for multiple conversations; use ch_...:mN",
        )
        .into());
    }
    Ok(first)
}

/// The session `reference` names among `keys`. A key without a file
/// identity has its directory canonicalised through `canonicaliser`.
pub fn resolve_conversation_ref(
    keys: &[AgentConversationKey],
    reference: &str,
    canonicaliser: &Arc<dyn Canonicaliser>,
) -> Result<ResolvedConversation> {
    let matches = |is_match: &dyn Fn(&AgentConversationKey) -> bool| {
        resolved_matches(keys, canonicaliser, is_match)
    };
    match validate_conversation_ref(reference)? {
        ConversationRefInput::Handle(prefix) => finish_resolution(
            reference,
            matches(&|key| key.conversation_ref().digest_hex.starts_with(&prefix)),
        ),
        ConversationRefInput::Path(path) => resolve_path(keys, reference, &path, canonicaliser),
        ConversationRefInput::IdOrFileName(name) => {
            let by_id = matches(&|key| session_id_matches(&key.session_id, &name));
            if by_id.is_empty() {
                resolve_file_name(keys, reference, &name, canonicaliser)
            } else {
                finish_resolution(reference, by_id)
            }
        }
    }
}

fn resolved_matches(
    keys: &[AgentConversationKey],
    canonicaliser: &Arc<dyn Canonicaliser>,
    is_match: impl FnMut(&AgentConversationKey) -> bool,
) -> Vec<ResolvedConversation> {
    matching_files(keys, canonicaliser, is_match)
        .map(|key| resolved_conversation_for_key(keys, key))
        .collect()
}

/// One key per transcript file, the first provider's.
fn matching_files<'k>(
    keys: &'k [AgentConversationKey],
    canonicaliser: &Arc<dyn Canonicaliser>,
    mut is_match: impl FnMut(&AgentConversationKey) -> bool,
) -> impl Iterator<Item = &'k AgentConversationKey> {
    let mut seen = SeenPaths::new(canonicaliser);
    keys.iter()
        .filter(move |key| is_match(key) && seen.insert(&key.path, Some(&key.address)))
}

/// The session whose transcript is the file at `path`. The path may be
/// relative, or reach the file through links or in another case on a
/// case-insensitive disk.
fn resolve_path(
    keys: &[AgentConversationKey],
    reference: &str,
    path: &Path,
    canonicaliser: &Arc<dyn Canonicaliser>,
) -> Result<ResolvedConversation> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut matches = resolved_matches(keys, canonicaliser, |key| {
        key.path == path || key.path == absolute
    });
    if matches.is_empty() {
        let directories = CanonicalDirectories::new(Arc::clone(canonicaliser));
        let named = directories.file_identity(path);
        matches = resolved_matches(keys, canonicaliser, |key| {
            key.address
                .file_identity(&key.path)
                .unwrap_or_else(|| directories.file_identity(&key.path))
                == named
        });
    }
    if matches.is_empty() {
        return Err(not_found_as_session(reference));
    }
    finish_resolution(reference, matches)
}

/// Resolve a bare file name only when exactly one transcript has it; every
/// Kimi Code transcript is `wire.jsonl`.
fn resolve_file_name(
    keys: &[AgentConversationKey],
    reference: &str,
    name: &str,
    canonicaliser: &Arc<dyn Canonicaliser>,
) -> Result<ResolvedConversation> {
    let named = matching_files(keys, canonicaliser, |key| key.session_filename == name)
        .take(2)
        .collect::<Vec<_>>();
    match named.as_slice() {
        [key] => Ok(resolved_conversation_for_key(keys, key)),
        [] => Err(not_found_as_session(reference)),
        _ => Err(AgentError::new(
            AgentErrorKind::AmbiguousRef,
            Some(reference),
            format!("several sessions have the file name {name}; pass the full path"),
        )
        .into()),
    }
}

fn not_found_as_session(reference: &str) -> AppError {
    AgentError::new(
        AgentErrorKind::NotFound,
        Some(reference),
        format!("{reference} was not found as a session ID, transcript path or file name"),
    )
    .into()
}

pub fn resolved_conversation_for_key(
    keys: &[AgentConversationKey],
    key: &AgentConversationKey,
) -> ResolvedConversation {
    let base = keys
        .iter()
        .map(AgentConversationKey::conversation_ref)
        .collect::<Vec<_>>();
    ResolvedConversation {
        key: key.clone(),
        reference: unique_emitted_reference(&key.conversation_ref(), &base),
    }
}

pub fn resolved_conversations_for_keys(keys: &[AgentConversationKey]) -> Vec<ResolvedConversation> {
    let base = keys
        .iter()
        .map(AgentConversationKey::conversation_ref)
        .collect::<Vec<_>>();
    keys.iter()
        .cloned()
        .zip(unique_emitted_references(&base))
        .map(|(key, reference)| ResolvedConversation { key, reference })
        .collect()
}

fn unique_emitted_references(base: &[AgentConversationRef]) -> Vec<AgentConversationRef> {
    let mut sorted = (0..base.len()).collect::<Vec<_>>();
    sorted.sort_unstable_by(|left, right| base[*left].digest_hex.cmp(&base[*right].digest_hex));

    let mut lengths = vec![MIN_EMITTED_DIGEST_HEX_LEN; base.len()];
    for (position, index) in sorted.iter().copied().enumerate() {
        let neighboring_prefix = position
            .checked_sub(1)
            .map(|previous| common_digest_prefix(&base[index], &base[sorted[previous]]))
            .into_iter()
            .chain(
                sorted
                    .get(position + 1)
                    .map(|next| common_digest_prefix(&base[index], &base[*next])),
            )
            .max()
            .unwrap_or(0);
        lengths[index] = neighboring_prefix
            .saturating_add(1)
            .clamp(MIN_EMITTED_DIGEST_HEX_LEN, DIGEST_HEX_LEN);
    }

    base.iter()
        .zip(lengths)
        .map(|(reference, len)| reference.clone().with_emitted_digest_hex_len(len))
        .collect()
}

fn common_digest_prefix(left: &AgentConversationRef, right: &AgentConversationRef) -> usize {
    left.digest_hex
        .bytes()
        .zip(right.digest_hex.bytes())
        .take_while(|(left, right)| left == right)
        .count()
}

fn unique_emitted_reference(
    reference: &AgentConversationRef,
    base: &[AgentConversationRef],
) -> AgentConversationRef {
    let len = (MIN_EMITTED_DIGEST_HEX_LEN..=DIGEST_HEX_LEN)
        .find(|len| {
            base.iter()
                .filter(|candidate| candidate.digest_hex[..*len] == reference.digest_hex[..*len])
                .count()
                == 1
        })
        .unwrap_or(DIGEST_HEX_LEN);
    reference.clone().with_emitted_digest_hex_len(len)
}

fn finish_resolution(
    reference: &str,
    matches: Vec<ResolvedConversation>,
) -> Result<ResolvedConversation> {
    match matches.as_slice() {
        [resolved] => Ok(resolved.clone()),
        [] => Err(AgentError::new(
            AgentErrorKind::NotFound,
            Some(reference),
            format!("conversation ref {reference} was not found"),
        )
        .into()),
        _ => {
            let candidates = matches
                .iter()
                .map(|m| {
                    format!(
                        "{} agent={} directory={} file={}",
                        m.reference.canonical(),
                        m.key.source.label(),
                        m.key.project_dir_name,
                        m.key.session_filename
                    )
                })
                .collect::<Vec<_>>()
                .join("\n  ");
            Err(AgentError::new(
                AgentErrorKind::AmbiguousRef,
                Some(reference),
                format!(
                    "ambiguous conversation ref; retry with one of these ch_ handles: {candidates}"
                ),
            )
            .into())
        }
    }
}

/// True when `reference` is a `ch_` handle at least as long as the handles
/// rearview prints. False for a shorter handle, a session ID, a path and a
/// file name.
pub(crate) fn is_handle_of_printed_length(reference: &str) -> bool {
    matches!(
        validate_conversation_ref(reference),
        Ok(ConversationRefInput::Handle(prefix)) if prefix.len() >= MIN_EMITTED_DIGEST_HEX_LEN
    )
}

fn validate_conversation_ref(reference: &str) -> Result<ConversationRefInput> {
    if let Some(hex) = reference.strip_prefix(HANDLE_PREFIX) {
        if hex.len() < MIN_PREFIX_HEX_LEN {
            return Err(AgentError::invalid_ref(
                reference,
                format!(
                    "conversation ref is too short; use at least {MIN_PREFIX_HEX_LEN} hex characters"
                ),
            )
            .into());
        }
        if hex.len() > DIGEST_HEX_LEN {
            return Err(AgentError::invalid_ref(
                reference,
                format!(
                    "conversation ref is too long; use at most {DIGEST_HEX_LEN} hex characters"
                ),
            )
            .into());
        }
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(AgentError::invalid_ref(
                reference,
                "conversation ref must contain hexadecimal digits",
            )
            .into());
        }
        return Ok(ConversationRefInput::Handle(hex.to_ascii_lowercase()));
    }
    if reference.is_empty() {
        return Err(AgentError::invalid_ref(
            reference,
            "use a ch_ handle, a session ID or a transcript path",
        )
        .into());
    }
    if reference.contains(['/', '\\']) {
        return Ok(ConversationRefInput::Path(
            crate::history::path::with_platform_separators(reference),
        ));
    }
    Ok(ConversationRefInput::IdOrFileName(reference.to_owned()))
}

/// The first and last message numbers of the range from `start` to `end`,
/// the two sides of its `..`; the last is `None` for an open end, `mA..`.
fn parse_message_range(start: &str, end: &str) -> Result<(usize, Option<usize>)> {
    let input = format!("{start}..{end}");
    if end.starts_with('.') {
        return Err(AgentError::invalid_ref(
            &input,
            "invalid message range; use mN, mA..mB or mA..",
        )
        .into());
    }
    if start.is_empty() {
        return Err(AgentError::invalid_ref(
            &input,
            "a message range starts at a message; use mA..mB, or mA.. to read to the end",
        )
        .into());
    }
    let first = parse_message_number(start)?;
    if end.is_empty() {
        return Ok((first, None));
    }
    let last = parse_message_number(end)?;
    if first > last {
        return Err(
            AgentError::invalid_ref(&input, "message range start must be before end").into(),
        );
    }
    Ok((first, Some(last)))
}

fn parse_message_number(input: &str) -> Result<usize> {
    let Some(number) = input.strip_prefix('m') else {
        return Err(AgentError::invalid_ref(input, "invalid message ref; expected mN").into());
    };
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
        return Err(AgentError::invalid_ref(input, "invalid message ref; expected mN").into());
    }
    let parsed = number
        .parse::<usize>()
        .map_err(|_| AgentError::invalid_ref(input, "invalid message ref; expected mN"))?;
    if parsed == 0 {
        return Err(AgentError::invalid_ref(input, "message refs are 1-based").into());
    }
    Ok(parsed)
}

fn digest_parts<'a>(parts: impl IntoIterator<Item = &'a str>) -> u128 {
    let mut hash = FNV_OFFSET;
    for part in parts {
        for byte in (part.len() as u64).to_le_bytes() {
            hash = (hash ^ byte as u128).wrapping_mul(FNV_PRIME);
        }
        for byte in part.as_bytes() {
            hash = (hash ^ *byte as u128).wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::provider::SessionRoot;
    use crate::history::provider::walk::SystemCanonicaliser;
    use crate::history::provider::walk::test_support::CountingCanonicaliser;
    use crate::history::sqlite_cache::SessionRoots;
    use std::sync::Arc;

    fn key(project: &str, filename: &str) -> AgentConversationKey {
        AgentConversationKey::new(
            project,
            filename,
            PathBuf::from(format!("/{project}/{filename}")),
        )
    }

    fn agent_error_kind(error: AppError) -> AgentErrorKind {
        match error {
            AppError::Agent(error) => error.kind,
            error => panic!("expected agent error, got {error}"),
        }
    }

    /// Claude Code files references under the project folder and doesn't
    /// canonicalise any directory.
    #[test]
    fn keys_of_sessions_recorded_in_one_directory_canonicalise_it_once() {
        let project = tempfile::tempdir().unwrap();
        for provider in crate::history::provider::providers() {
            let canonicaliser = Arc::new(CountingCanonicaliser::default());
            let directories = CanonicalDirectories::new(canonicaliser.clone());
            let recorded = RecordedSession {
                project_dir: Some(project.path().to_path_buf()),
                session_id: "recorded-session".to_owned(),
            };
            let projects: Vec<String> = ["first", "second", "third"]
                .into_iter()
                .filter_map(|name| {
                    let stub = SessionStub {
                        locator: Path::new("/sessions").join(format!("{name}.jsonl")),
                        subagents: Vec::new(),
                        cache_key: name.to_owned(),
                        fingerprint: crate::history::provider::Fingerprint::UNKNOWN,
                    };
                    let address =
                        AgentConversationKey::address_for_test(provider.source(), &stub.locator);
                    session_key(*provider, &stub, Some(&recorded), &directories, address)
                        .map(|key| key.project_dir_name)
                })
                .collect();

            let name = provider.labels().name;
            let expected = if provider.source() == Source::Claude {
                Vec::new()
            } else {
                vec![project.path().to_path_buf()]
            };
            assert_eq!(
                canonicaliser.canonicalised(),
                expected,
                "{name}'s keys canonicalise the recorded directory once, or not at all when the \
                 agent files references under the project folder"
            );
            assert!(
                projects.windows(2).all(|pair| pair[0] == pair[1]),
                "{name}'s keys file the sessions under one project: {projects:?}"
            );
        }
    }

    /// Emitted references are a compatibility contract: users record them and the
    /// agent CLI resolves them later. A digest may only move together with the
    /// namespace version that produced it, never as a side effect of a refactor.
    #[test]
    fn emitted_refs_and_project_ids_are_pinned() {
        let claude = key("-tmp-project", "12345678-1234-4234-9234-123456789abc.jsonl");
        let pi = AgentConversationKey {
            source: Source::Pi,
            project_dir_name: "/tmp/project".to_owned(),
            session_filename: "session.jsonl".to_owned(),
            session_id: "pinned-session".to_owned(),
            path: PathBuf::from("/sessions/session.jsonl"),
            address: AgentConversationKey::address_for_test(
                Source::Pi,
                Path::new("/sessions/session.jsonl"),
            ),
            subagents: Vec::new(),
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            transcript_bytes: None,
        };
        let omp = AgentConversationKey {
            source: Source::Omp,
            ..pi.clone()
        };
        let codex = AgentConversationKey {
            source: Source::Codex,
            ..pi.clone()
        };
        let kimi = AgentConversationKey {
            source: Source::Kimi,
            ..pi.clone()
        };
        let opencode = AgentConversationKey {
            source: Source::OpenCode,
            ..pi.clone()
        };

        for (key, expected_ref, expected_project) in [
            (claude, "ch_2eb29a5ff6fe", "pr_43f686a8bc2ab51b"),
            (pi, "ch_659c5686656c", "pr_c9e9570f0b65ac69"),
            (omp, "ch_4f3fc618223b", "pr_6ce38c1b3f996862"),
            (codex, "ch_439b4a97d6e4", "pr_8e04fd81f1edba6b"),
            (kimi, "ch_7f12cac5c837", "pr_e19cb78e655828e3"),
            (opencode, "ch_40cf9b70fc8d", "pr_9830c36f678e982b"),
        ] {
            let label = key.source.label();
            assert_eq!(
                key.conversation_ref().canonical(),
                expected_ref,
                "{label} conversation ref changed"
            );
            assert_eq!(
                key.project_id(),
                expected_project,
                "{label} project id changed"
            );
        }
    }

    #[test]
    fn pi_refs_include_source_project_and_header_session_identity() {
        let pi = AgentConversationKey {
            source: Source::Pi,
            project_dir_name: "/tmp/project".to_owned(),
            session_filename: "2024_custom_id_with_underscores.jsonl".to_owned(),
            session_id: "custom_id_with_underscores".to_owned(),
            path: PathBuf::from("/sessions/2024_custom_id_with_underscores.jsonl"),
            address: AgentConversationKey::address_for_test(
                Source::Pi,
                Path::new("/sessions/2024_custom_id_with_underscores.jsonl"),
            ),
            subagents: Vec::new(),
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            transcript_bytes: None,
        };
        let other_project = AgentConversationKey {
            project_dir_name: "/tmp/other".to_owned(),
            ..pi.clone()
        };
        let claude = key("/tmp/project", "custom_id_with_underscores.jsonl");
        let omp = AgentConversationKey {
            source: Source::Omp,
            ..pi.clone()
        };

        assert_eq!(pi.conversation_ref().uuid(), "custom_id_with_underscores");
        assert_ne!(
            pi.conversation_ref().full_ref(),
            other_project.conversation_ref().full_ref()
        );
        assert_ne!(
            pi.conversation_ref().full_ref(),
            omp.conversation_ref().full_ref()
        );
        assert_ne!(
            pi.conversation_ref().full_ref(),
            claude.conversation_ref().full_ref()
        );
        assert!(pi.conversation_ref().canonical().starts_with("ch_"));
    }

    #[test]
    fn pi_refs_distinguish_duplicate_session_ids_in_one_project() {
        let first = AgentConversationKey {
            source: Source::Pi,
            project_dir_name: "/tmp/project".to_owned(),
            session_filename: "first.jsonl".to_owned(),
            session_id: "copied-session".to_owned(),
            path: PathBuf::from("/sessions/first.jsonl"),
            address: AgentConversationKey::address_for_test(
                Source::Pi,
                Path::new("/sessions/first.jsonl"),
            ),
            subagents: Vec::new(),
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            transcript_bytes: None,
        };
        let second = AgentConversationKey {
            session_filename: "second.jsonl".to_owned(),
            path: PathBuf::from("/sessions/second.jsonl"),
            ..first.clone()
        };

        assert_ne!(
            first.conversation_ref().full_ref(),
            second.conversation_ref().full_ref()
        );
        let keys = vec![first, second];
        for resolved in resolved_conversations_for_keys(&keys) {
            assert_eq!(
                resolve_conversation_ref(
                    &keys,
                    &resolved.reference.canonical(),
                    &SystemCanonicaliser::shared()
                )
                .unwrap()
                .key
                .path,
                resolved.key.path
            );
        }
    }

    #[test]
    fn emitted_refs_extend_colliding_minimum_prefixes() {
        let mut first = AgentConversationRef::from_parts("project-a", "one.jsonl");
        first.digest_hex = "aaaaaaaaaaaa0bbbbbbbbbbbbbbbbbbb".to_string();
        let mut second = AgentConversationRef::from_parts("project-b", "two.jsonl");
        second.digest_hex = "aaaaaaaaaaaa1ccccccccccccccccccc".to_string();

        let emitted = unique_emitted_references(&[first, second]);

        assert_eq!(emitted[0].canonical(), "ch_aaaaaaaaaaaa0");
        assert_eq!(emitted[1].canonical(), "ch_aaaaaaaaaaaa1");
    }

    #[test]
    fn emitted_refs_keep_documented_twelve_hex_minimum() {
        let refs = unique_emitted_references(&[
            AgentConversationRef::from_parts("project-a", "one.jsonl"),
            AgentConversationRef::from_parts("project-b", "two.jsonl"),
        ]);

        assert!(
            refs.iter()
                .all(|reference| reference.canonical().len() == 15)
        );
    }

    #[test]
    fn bulk_resolution_matches_individual_resolution() {
        let keys = (0..500)
            .map(|index| {
                key(
                    &format!("project-{}", index % 17),
                    &format!("{index}.jsonl"),
                )
            })
            .collect::<Vec<_>>();

        let bulk = resolved_conversations_for_keys(&keys);
        let individual = keys
            .iter()
            .map(|key| resolved_conversation_for_key(&keys, key))
            .collect::<Vec<_>>();

        assert_eq!(bulk, individual);
    }

    #[test]
    fn duplicate_full_digests_emit_full_refs() {
        let mut first = AgentConversationRef::from_parts("project-a", "one.jsonl");
        first.digest_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let mut second = AgentConversationRef::from_parts("project-b", "two.jsonl");
        second.digest_hex = first.digest_hex.clone();

        let emitted = unique_emitted_references(&[first, second]);

        assert!(
            emitted
                .iter()
                .all(|reference| reference.canonical() == "ch_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    #[test]
    fn project_identity_distinguishes_duplicate_uuids() {
        let filename = "12345678-1234-4234-9234-123456789abc.jsonl";
        assert_ne!(
            key("project-a", filename).project_id(),
            key("project-b", filename).project_id()
        );
    }

    #[test]
    fn canonical_ref_is_internal_digest_ref() {
        let reference = AgentConversationRef::from_parts(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        );
        assert_eq!(reference.canonical(), "ch_98bd40760a01");
        assert_eq!(reference.full_ref().len(), "ch_".len() + DIGEST_HEX_LEN);
        assert_eq!(reference.uuid(), "12345678-1234-4234-9234-123456789abc");
        assert_eq!(
            reference,
            AgentConversationRef::from_parts(
                "project-a",
                "12345678-1234-4234-9234-123456789abc.jsonl"
            )
        );
    }

    #[test]
    fn same_uuid_across_projects_has_distinct_internal_refs() {
        let first =
            key("project-a", "12345678-1234-4234-9234-123456789abc.jsonl").conversation_ref();
        let second =
            key("project-b", "12345678-1234-4234-9234-123456789abc.jsonl").conversation_ref();
        assert_ne!(first.full_ref(), second.full_ref());
        assert_eq!(first.uuid(), second.uuid());
    }

    fn key_of(
        source: Source,
        project: &str,
        filename: &str,
        session_id: &str,
    ) -> AgentConversationKey {
        let path = Path::new("/sessions")
            .join(project.trim_start_matches('/'))
            .join(filename);
        AgentConversationKey {
            source,
            project_dir_name: project.to_owned(),
            session_filename: filename.to_owned(),
            session_id: session_id.to_owned(),
            address: AgentConversationKey::address_for_test(source, &path),
            path,
            subagents: Vec::new(),
            publication: Publication::Unpublished {
                discovered: Vec::new(),
            },
            transcript_bytes: None,
        }
    }

    #[test]
    fn hex_session_id_resolves_in_any_case() {
        let uuid = "12345678-1234-4234-9234-123456789abc";
        let keys = vec![key("project-a", &format!("{uuid}.jsonl"))];

        let resolved =
            resolve_conversation_ref(&keys, &uuid.to_uppercase(), &SystemCanonicaliser::shared())
                .unwrap();

        assert_eq!(resolved.key, keys[0]);
    }

    #[test]
    fn opencode_session_id_resolves_only_in_its_own_case() {
        let keys = vec![key_of(
            Source::OpenCode,
            "/tmp/project",
            "ses_AbC123.jsonl",
            "ses_AbC123",
        )];

        assert_eq!(
            resolve_conversation_ref(&keys, "ses_AbC123", &SystemCanonicaliser::shared())
                .unwrap()
                .key,
            keys[0]
        );
        assert_eq!(
            agent_error_kind(
                resolve_conversation_ref(&keys, "ses_abc123", &SystemCanonicaliser::shared())
                    .unwrap_err()
            ),
            AgentErrorKind::NotFound
        );
    }

    #[test]
    fn codex_thread_id_resolves() {
        let thread = "019f0000-0000-7000-8000-00000000000a";
        let keys = vec![key_of(
            Source::Codex,
            "/tmp/project",
            &format!("rollout-2026-08-01T10-00-00-{thread}.jsonl"),
            thread,
        )];

        assert_eq!(
            resolve_conversation_ref(&keys, thread, &SystemCanonicaliser::shared())
                .unwrap()
                .key,
            keys[0]
        );
    }

    #[test]
    fn pi_session_id_or_file_name_resolves_with_its_range_and_hit() {
        let uuid = "01a082ad-c8d8-7149-8d3e-dd8f74bb7ed4";
        let file_name = format!("2026-09-08T20-20-22-361Z_{uuid}.jsonl");
        let pi = key_of(Source::Pi, "/tmp/project", &file_name, uuid);
        let keys = vec![pi.clone()];

        for input in [uuid, file_name.as_str()] {
            let read = parse_read_ref(&format!("{input}:m2..m4")).unwrap();
            assert_eq!(read.range, Some(parent_range(2, 4)));
            let resolved =
                resolve_conversation_ref(&keys, &read.conversation, &SystemCanonicaliser::shared())
                    .unwrap();
            assert_eq!(resolved.key, pi);
            let hit = parse_hit_ref(&format!("{input}:m3")).unwrap();
            let resolved_hit = resolve_conversation_ref(
                &keys,
                hit.conversation.as_deref().unwrap(),
                &SystemCanonicaliser::shared(),
            )
            .unwrap();
            hit_conversation(&[(read, resolved)], Some(&resolved_hit)).unwrap();
        }
    }

    #[test]
    fn file_pi_and_omp_both_discover_resolves_to_first_providers_session() {
        let uuid = "01a082ad-c8d8-7149-8d3e-dd8f74bb7ed4";
        let file_name = format!("2026-09-08T20-20-22-361Z_{uuid}.jsonl");
        let pi = key_of(Source::Pi, "/tmp/project", &file_name, uuid);
        let omp = AgentConversationKey {
            source: Source::Omp,
            ..pi.clone()
        };
        let keys = vec![pi.clone(), omp];

        for input in [uuid, file_name.as_str()] {
            assert_eq!(
                resolve_conversation_ref(&keys, input, &SystemCanonicaliser::shared())
                    .unwrap()
                    .key,
                pi
            );
        }
    }

    #[test]
    fn unknown_session_id_is_not_found() {
        let keys = vec![key(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        )];

        let error = resolve_conversation_ref(
            &keys,
            "00000000-0000-0000-0000-000000000000",
            &SystemCanonicaliser::shared(),
        )
        .unwrap_err();

        assert!(
            error.to_string().contains(
                "00000000-0000-0000-0000-000000000000 was not found as a session ID, \
                 transcript path or file name"
            ),
            "{error}"
        );
        assert_eq!(agent_error_kind(error), AgentErrorKind::NotFound);
    }

    #[test]
    fn session_id_two_sessions_carry_is_ambiguous_and_names_each_handle() {
        let uuid = "12345678-1234-4234-9234-123456789abc";
        let keys = vec![
            key("-tmp-first", &format!("{uuid}.jsonl")),
            key("-tmp-second", &format!("{uuid}.jsonl")),
        ];

        let error =
            resolve_conversation_ref(&keys, uuid, &SystemCanonicaliser::shared()).unwrap_err();

        let detail = error.to_string();
        assert!(detail.contains("retry with"), "{detail}");
        assert!(
            detail.contains(&format!("agent={}", Source::Claude.label())),
            "{detail}"
        );
        for key in &keys {
            let handle = resolved_conversation_for_key(&keys, key)
                .reference
                .canonical();
            assert!(detail.contains(&handle), "{detail}");
            assert!(detail.contains(&key.project_dir_name), "{detail}");
            assert_eq!(
                resolve_conversation_ref(&keys, &handle, &SystemCanonicaliser::shared())
                    .unwrap()
                    .key,
                *key
            );
        }
        assert_eq!(agent_error_kind(error), AgentErrorKind::AmbiguousRef);
    }

    #[test]
    fn file_name_several_sessions_share_asks_for_full_path() {
        let keys = vec![
            key_of(
                Source::Kimi,
                "/tmp/one",
                "wire.jsonl",
                "11111111-1111-4111-8111-111111111111",
            ),
            key_of(
                Source::Kimi,
                "/tmp/two",
                "wire.jsonl",
                "22222222-2222-4222-8222-222222222222",
            ),
        ];

        let error = resolve_conversation_ref(&keys, "wire.jsonl", &SystemCanonicaliser::shared())
            .unwrap_err();

        let detail = error.to_string();
        assert!(
            detail.contains("several sessions have the file name wire.jsonl; pass the full path"),
            "{detail}"
        );
        assert!(!detail.contains("ch_"), "{detail}");
        assert_eq!(agent_error_kind(error), AgentErrorKind::AmbiguousRef);
    }

    #[test]
    fn transcript_path_resolves_to_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("12345678-1234-4234-9234-123456789abc.jsonl");
        std::fs::write(&path, "").unwrap();
        let keys = vec![AgentConversationKey::new(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
            path.clone(),
        )];
        let typed = path.to_str().unwrap();

        let read = parse_read_ref(&format!("{typed}:m2")).unwrap();

        assert_eq!(read.conversation, typed);
        assert_eq!(read.range, Some(ThreadRange::one(Thread::Parent, 2)));
        assert_eq!(
            resolve_conversation_ref(&keys, &read.conversation, &SystemCanonicaliser::shared())
                .unwrap()
                .key,
            keys[0]
        );
    }

    #[test]
    fn transcript_path_spelled_another_way_resolves_to_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let file_name = "12345678-1234-4234-9234-123456789abc.jsonl";
        let path = dir.path().join(file_name);
        std::fs::write(&path, "").unwrap();
        let keys = vec![AgentConversationKey::new(
            "project-a",
            file_name,
            path.clone(),
        )];
        let detour = dir
            .path()
            .join("..")
            .join(dir.path().file_name().unwrap())
            .join(file_name);

        let resolved = resolve_conversation_ref(
            &keys,
            detour.to_str().unwrap(),
            &SystemCanonicaliser::shared(),
        )
        .unwrap();

        assert_eq!(resolved.key, keys[0]);
    }

    /// Kimi Code names every transcript `wire.jsonl`. A path named through
    /// a link finds its session among keys a discovery listed by
    /// canonicalising the named directory alone, not each key's file.
    #[test]
    fn named_path_canonicalises_its_directory_once_and_doesnt_canonicalise_listed_keys() {
        let dir = tempfile::tempdir().unwrap();
        let root = SessionRoot::new(dir.path());
        let canonicaliser = Arc::new(CountingCanonicaliser::default());
        let shared: Arc<dyn Canonicaliser> = canonicaliser.clone();
        let roots = SessionRoots::of(&root, shared.as_ref());
        let keys: Vec<AgentConversationKey> = ["first", "second", "third"]
            .into_iter()
            .map(|session| {
                let path = dir.path().join(session).join("wire.jsonl");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, "").unwrap();
                AgentConversationKey {
                    address: SessionAddress::new(
                        Source::Claude.provider().storage().cache(),
                        Source::Claude,
                        roots.clone(),
                        session.to_owned(),
                    ),
                    ..AgentConversationKey::new(session, "wire.jsonl", path)
                }
            })
            .collect();
        let canonicalised_by_listing = canonicaliser.canonicalised().len();
        let named_directory = dir.path().join("linked");
        crate::history::provider::walk::test_support::link_directory(
            &dir.path().join("second"),
            &named_directory,
        );

        let resolved = resolve_conversation_ref(
            &keys,
            named_directory.join("wire.jsonl").to_str().unwrap(),
            &shared,
        )
        .unwrap();

        assert_eq!(resolved.key, keys[1]);
        assert_eq!(
            canonicaliser.canonicalised()[canonicalised_by_listing..],
            [named_directory],
            "the lookup canonicalises the named directory alone"
        );
    }

    #[test]
    fn windows_path_keeps_its_drive_colon_and_splits_off_only_range() {
        let path = r"C:\sessions\project\12345678-1234-4234-9234-123456789abc.jsonl";

        let whole = parse_read_ref(path).unwrap();
        let ranged = parse_read_ref(&format!("{path}:m2..m4")).unwrap();
        let hit = parse_hit_ref(&format!("{path}:m3")).unwrap();

        assert_eq!(whole.conversation, path);
        assert_eq!(whole.range, None);
        assert_eq!(ranged.conversation, path);
        assert_eq!(ranged.range, Some(parent_range(2, 4)));
        assert_eq!(hit.conversation.as_deref(), Some(path));
        assert_eq!(hit.range, ThreadRange::one(Thread::Parent, 3));
    }

    #[test]
    fn windows_path_with_forward_slashes_keeps_its_drive_colon() {
        let path = "C:/sessions/project/12345678-1234-4234-9234-123456789abc.jsonl";

        let read = parse_read_ref(&format!("{path}:s3")).unwrap();
        let outline = parse_outline_ref(&format!("{path}:m2..m4")).unwrap();

        assert_eq!((read.conversation.as_str(), read.subagent), (path, Some(3)));
        assert_eq!(
            (outline.conversation.as_str(), outline.range),
            (path, Some(parent_range(2, 4)))
        );
    }

    /// `mA..mB` of the session's own messages.
    fn parent_range(start: usize, end: usize) -> ThreadRange {
        ThreadRange::closed(Thread::Parent, start, end)
    }

    #[test]
    fn sub_agent_ref_names_its_handle_without_range() {
        let read = parse_read_ref("ch_daf6a2fffad6:s326").unwrap();

        assert_eq!(read.conversation, "ch_daf6a2fffad6");
        assert_eq!((read.subagent, read.range), (Some(326), None));
        for invalid in [
            "ch_daf6a2fffad6:s0",
            "ch_daf6a2fffad6:s3x",
            "ch_daf6a2fffad6:s",
        ] {
            assert!(parse_read_ref(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn subagent_message_refs_name_messages_in_its_thread() {
        let thread = Thread::Subagent(3);
        let range = ThreadRange::closed(thread, 2, 9);

        assert_eq!(
            parse_read_ref("ch_12345678:s3:m2").unwrap().range,
            Some(ThreadRange::one(thread, 2))
        );
        for reference in ["ch_12345678:s3:m2..m9", "ch_12345678:s3:m2..s3:m9"] {
            let read = parse_read_ref(reference).unwrap();
            assert_eq!(
                (read.range, read.subagent),
                (Some(range), None),
                "{reference} names s3's m2..m9"
            );
        }
        let call = parse_read_ref("ch_12345678:s3:m5.2").unwrap();
        assert_eq!(
            (call.range, call.call),
            (Some(ThreadRange::one(thread, 5)), Some(CallRange::one(2)))
        );
    }

    #[test]
    fn range_across_two_threads_is_invalid_ref() {
        for reference in ["ch_12345678:m5..s3:m2", "ch_12345678:s3:m2..s4:m1"] {
            let error = parse_read_ref(reference).unwrap_err();

            assert!(
                error.to_string().contains("a range stays in one thread"),
                "{reference} is a range of two threads: {error}"
            );
            assert_eq!(agent_error_kind(error), AgentErrorKind::InvalidRef);
        }
    }

    #[test]
    fn hit_names_subagents_messages_alone_or_after_conversation() {
        let range = ThreadRange::one(Thread::Subagent(3), 2);

        let bare = parse_hit_ref("s3:m2..m2").unwrap();
        let qualified = parse_hit_ref("ch_12345678:s3:m2..m2").unwrap();

        assert_eq!((bare.conversation, bare.range), (None, range));
        assert_eq!(
            (qualified.conversation.as_deref(), qualified.range),
            (Some("ch_12345678"), range)
        );
    }

    #[test]
    fn resolves_internal_digest_prefix() {
        let keys = vec![
            key("project-a", "12345678-1234-4234-9234-123456789abc.jsonl"),
            key("project-b", "87654321-1234-4234-9234-123456789abc.jsonl"),
        ];
        let internal = AgentConversationRef::from_parts(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        )
        .digest_hex;
        let resolved = resolve_conversation_ref(
            &keys,
            &format!("ch_{}", &internal[..8]),
            &SystemCanonicaliser::shared(),
        )
        .unwrap();
        assert_eq!(
            resolved.key.session_filename,
            "12345678-1234-4234-9234-123456789abc.jsonl"
        );
    }

    #[test]
    fn ambiguous_prefix_reports_canonical_candidates() {
        let first = key("project-a", "12345678-1234-4234-9234-123456789abc.jsonl");
        let second = key("project-c", "12345678-ffff-4234-9234-123456789abc.jsonl");
        let first_ref = first.conversation_ref();
        let second_ref = second.conversation_ref();
        let err = finish_resolution(
            &first_ref.canonical(),
            vec![
                ResolvedConversation {
                    key: first,
                    reference: first_ref.clone(),
                },
                ResolvedConversation {
                    key: second,
                    reference: second_ref,
                },
            ],
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("ambiguous conversation ref"));
        assert!(message.contains(&first_ref.canonical()));
        assert!(message.contains("12345678-ffff-4234-9234-123456789abc.jsonl"));
    }

    #[test]
    fn maps_ref_failures_to_precise_kinds() {
        let keys = vec![key(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        )];
        assert_eq!(
            agent_error_kind(parse_read_ref("ch_nothexxx").unwrap_err()),
            AgentErrorKind::InvalidRef
        );
        assert_eq!(
            agent_error_kind(
                resolve_conversation_ref(&keys, "ch_12345678", &SystemCanonicaliser::shared())
                    .unwrap_err()
            ),
            AgentErrorKind::NotFound
        );
        assert_eq!(
            agent_error_kind(
                resolve_conversation_ref(&keys, "bad-ref", &SystemCanonicaliser::shared())
                    .unwrap_err()
            ),
            AgentErrorKind::NotFound
        );

        let first = keys[0].clone();
        let second = key("project-c", "12345678-ffff-4234-9234-123456789abc.jsonl");
        let first_ref = first.conversation_ref();
        let second_ref = second.conversation_ref();
        assert_eq!(
            agent_error_kind(
                finish_resolution(
                    &first_ref.canonical(),
                    vec![
                        ResolvedConversation {
                            key: first,
                            reference: first_ref,
                        },
                        ResolvedConversation {
                            key: second,
                            reference: second_ref,
                        },
                    ],
                )
                .unwrap_err(),
            ),
            AgentErrorKind::AmbiguousRef
        );
    }

    #[test]
    fn handle_of_printed_length_is_ch_handle_of_twelve_hex_digits_or_more() {
        let uuid = "12345678-1234-4234-9234-123456789abc";
        for (reference, expected) in [
            ("ch_1234abcd5678", true),
            ("CH_1234abcd5678", false),
            ("ch_1234ABCD5678", true),
            (&format!("ch_{}", "a".repeat(32)), true),
            ("ch_1234abcd567", false),
            ("ch_12345678", false),
            ("ch_1234abcd567x", false),
            (uuid, false),
            ("/tmp/session.jsonl", false),
            ("wire.jsonl", false),
        ] {
            assert_eq!(
                is_handle_of_printed_length(reference),
                expected,
                "{reference} is a handle of printed length: {expected}"
            );
        }
    }

    #[test]
    fn read_ref_rejects_invalid_forms() {
        assert!(
            parse_read_ref("ch_1234567")
                .unwrap_err()
                .to_string()
                .contains("too short")
        );
        let open_start = parse_read_ref("ch_12345678:..m5").unwrap_err().to_string();
        assert!(
            open_start.contains("a message range starts at a message"),
            "{open_start}"
        );
        assert!(
            parse_read_ref("ch_12345678:m..m2")
                .unwrap_err()
                .to_string()
                .contains("invalid message ref")
        );
        assert!(
            parse_read_ref("ch_12345678:m3..m2")
                .unwrap_err()
                .to_string()
                .contains("start must be before end")
        );
        assert!(
            parse_read_ref("ch_12345678:1")
                .unwrap_err()
                .to_string()
                .contains("expected mN")
        );
    }

    fn agent_error_kind_and_detail(error: AppError) -> (AgentErrorKind, String) {
        match error {
            AppError::Agent(error) => (error.kind, error.detail),
            error => panic!("expected agent error, got {error}"),
        }
    }

    #[test]
    fn read_ref_without_read_form_after_its_conversation_names_forms() {
        for reference in [
            "ch_daf6a2fffad6:REF:s286",
            "ch_1234abcd5678:bad/s3",
            "ch_1234abcd5678:/s3",
            r"ch_1234abcd5678:\s3",
            "12345678-1234-4234-9234-123456789abc:REF:s3",
            r"C:\sessions\12345678-1234-4234-9234-123456789abc.jsonl:REF:s3",
        ] {
            let error = parse_read_ref(reference).unwrap_err();

            assert_eq!(
                agent_error_kind_and_detail(error),
                (AgentErrorKind::InvalidRef, REF_FORMS.to_owned()),
                "{reference}"
            );
        }
    }

    #[test]
    fn path_not_found_with_colon_after_its_drive_names_forms_after_conversation() {
        let keys = vec![key(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        )];
        let reference = r"C:\s\x.jsonl:bad/s3";
        let not_found = format!(
            "{reference} was not found as a session ID, transcript path or file name; {REF_FORMS}"
        );

        let read = parse_read_ref(reference)
            .unwrap()
            .resolve_conversation(&keys, &SystemCanonicaliser::shared())
            .unwrap_err();
        let outline = parse_outline_ref(reference)
            .unwrap()
            .resolve_conversation(&keys, &SystemCanonicaliser::shared())
            .unwrap_err();

        assert_eq!(
            agent_error_kind_and_detail(read),
            (AgentErrorKind::NotFound, not_found.clone())
        );
        assert_eq!(
            agent_error_kind_and_detail(outline),
            (AgentErrorKind::NotFound, not_found)
        );
    }

    #[test]
    fn path_not_found_without_colon_after_its_drive_doesnt_name_forms() {
        let keys = vec![key(
            "project-a",
            "12345678-1234-4234-9234-123456789abc.jsonl",
        )];
        let reference = r"C:\s\x.jsonl";

        let error = parse_read_ref(reference)
            .unwrap()
            .resolve_conversation(&keys, &SystemCanonicaliser::shared())
            .unwrap_err();

        assert_eq!(
            agent_error_kind_and_detail(error),
            (
                AgentErrorKind::NotFound,
                format!("{reference} was not found as a session ID, transcript path or file name")
            )
        );
    }

    #[test]
    fn path_keeps_colon_in_directory_name() {
        let read =
            parse_read_ref("/tmp/a:b/12345678-1234-4234-9234-123456789abc.jsonl:m2").unwrap();

        assert_eq!(
            read.conversation,
            "/tmp/a:b/12345678-1234-4234-9234-123456789abc.jsonl"
        );
        assert_eq!(read.range, Some(ThreadRange::one(Thread::Parent, 2)));
    }

    #[test]
    fn call_ref_names_its_message_and_call() {
        let reference = parse_read_ref("ch_12345678:m1006.15").unwrap();

        assert_eq!(
            (reference.range, reference.call),
            (
                Some(ThreadRange::one(Thread::Parent, 1006)),
                Some(CallRange::one(15))
            )
        );
    }

    #[test]
    fn call_range_names_its_message_and_calls() {
        for (reference, thread) in [
            ("ch_12345678:m7.2..4", Thread::Parent),
            ("ch_12345678:s3:m7.2..4", Thread::Subagent(3)),
        ] {
            let parsed = parse_read_ref(reference).unwrap();

            assert_eq!(
                (parsed.range, parsed.call),
                (
                    Some(ThreadRange::one(thread, 7)),
                    Some(CallRange { first: 2, last: 4 })
                ),
                "{reference}"
            );
            assert_eq!(
                parsed.address().as_deref(),
                reference.strip_prefix("ch_12345678:")
            );
        }
        assert_eq!(
            parse_read_ref("ch_12345678:m7.2..2")
                .unwrap()
                .address()
                .as_deref(),
            Some("m7.2"),
            "a range of one call names it as its address does"
        );
        for (reference, detail) in [
            (
                "ch_12345678:m7.4..2",
                "call range start must not be after end",
            ),
            ("ch_12345678:m7.2..m7.4", "invalid message ref; expected mN"),
        ] {
            assert_eq!(
                agent_error_kind_and_detail(parse_read_ref(reference).unwrap_err()),
                (AgentErrorKind::InvalidRef, detail.to_owned()),
                "{reference}"
            );
        }
    }

    #[test]
    fn outline_ref_outline_doesnt_accept_names_forms_it_accepts() {
        for reference in ["ch_12345678:REF:s3", "ch_12345678:/s3", r"ch_12345678:\s3"] {
            let error = parse_outline_ref(reference).unwrap_err();

            assert_eq!(
                agent_error_kind_and_detail(error),
                (AgentErrorKind::InvalidRef, REF_FORMS.to_owned()),
                "{reference}"
            );
        }
    }

    /// The conversation and address of each ref `agent read` of `arguments`
    /// names.
    fn listed(arguments: &[&str]) -> Vec<(String, Option<String>)> {
        let arguments = arguments
            .iter()
            .map(|argument| argument.to_string())
            .collect::<Vec<_>>();
        parse_read_refs(&arguments)
            .unwrap()
            .into_iter()
            .map(|reference| (reference.conversation.clone(), reference.address()))
            .collect()
    }

    #[test]
    fn read_list_splits_at_commas_and_address_alone_uses_conversation_ref_before_it() {
        let ref_of = |conversation: &str, address: Option<&str>| {
            (conversation.to_owned(), address.map(str::to_owned))
        };
        for arguments in [
            &["ch_12345678:m3,m5..m7,s2:m1,ma_cb848a543e3d8e2d,ch_87654321"][..],
            &[
                "ch_12345678:m3",
                "m5..m7,s2:m1",
                "ma_cb848a543e3d8e2d",
                "ch_87654321",
            ],
        ] {
            assert_eq!(
                listed(arguments),
                [
                    ref_of("ch_12345678", Some("m3")),
                    ref_of("ch_12345678", Some("m5..m7")),
                    ref_of("ch_12345678", Some("s2:m1")),
                    ref_of("ch_12345678", Some("ma_cb848a543e3d8e2d")),
                    ref_of("ch_87654321", None),
                ],
                "{arguments:?}"
            );
        }
        assert_eq!(
            listed(&["ch_12345678:m3,ch_87654321:m5"]),
            [
                ref_of("ch_12345678", Some("m3")),
                ref_of("ch_87654321", Some("m5"))
            ]
        );
    }

    #[test]
    fn transcript_path_containing_comma_reads_as_one_ref() {
        for path in [
            "/tmp/a,b/12345678-1234-4234-9234-123456789abc.jsonl",
            r"C:\a,b\12345678-1234-4234-9234-123456789abc.jsonl:m2",
            "/tmp/notes,12345678-1234-4234-9234-123456789abc.jsonl",
            r"C:\work,m2\12345678-1234-4234-9234-123456789abc.jsonl",
            "/data/run,s1/12345678-1234-4234-9234-123456789abc.jsonl",
            "/data/run,ma_cb848a543e3d8e2d/12345678-1234-4234-9234-123456789abc.jsonl",
        ] {
            let conversation = split_message_range(path).0;
            assert_eq!(
                listed(&[path]),
                [(
                    conversation.to_owned(),
                    parse_read_ref(path).unwrap().address()
                )],
                "read of {path} names one transcript"
            );
            for parsed in [parse_outline_ref(path), parse_within_ref(path)] {
                assert_eq!(
                    parsed
                        .map(|reference| reference.conversation)
                        .ok()
                        .as_deref(),
                    Some(conversation),
                    "outline and within of {path} name one transcript"
                );
            }
        }
        assert_eq!(
            listed(&["/tmp/a/12345678-1234-4234-9234-123456789abc.jsonl:m2,m4"]).len(),
            2,
            "a path's ref and an address after it are a list"
        );
    }

    #[test]
    fn file_name_opening_as_sub_agent_after_ref_is_ref_of_its_own() {
        assert_eq!(
            listed(&["ch_12345678:m3", "s1-notes.jsonl"]),
            [
                ("ch_12345678".to_owned(), Some("m3".to_owned())),
                ("s1-notes.jsonl".to_owned(), None)
            ]
        );
    }

    #[test]
    fn malformed_address_in_list_reports_its_own_error_on_every_command() {
        for (reference, part, detail) in [
            (
                "ch_12345678:m3,m7.4..2",
                "m7.4..2",
                "call range start must not be after end",
            ),
            (
                "ch_12345678:m3,ma_12",
                "ma_12",
                "message anchor must use ma_ followed by 16 hexadecimal characters",
            ),
        ] {
            let read = parse_read_refs(&[reference.to_owned()]).map(|_| ());
            for (command, error) in [
                ("read", read),
                ("outline", parse_outline_ref(reference).map(|_| ())),
                ("within", parse_within_ref(reference).map(|_| ())),
            ] {
                let AppError::Agent(error) = error.unwrap_err() else {
                    panic!("{command} {reference} fails with an agent error");
                };
                assert_eq!(
                    (
                        error.kind,
                        error.reference.as_deref(),
                        error.detail.as_str()
                    ),
                    (AgentErrorKind::InvalidRef, Some(part), detail),
                    "{command} {reference} reports the error of {part}"
                );
            }
        }
    }

    #[test]
    fn anchor_after_conversation_names_its_message_on_every_command() {
        let reference = "ch_12345678:ma_cb848a543e3d8e2d";
        for parsed in [
            parse_read_ref(reference),
            parse_outline_ref(reference),
            parse_within_ref(reference),
        ] {
            let parsed = parsed.unwrap();
            assert_eq!(
                (parsed.anchor.as_deref(), parsed.range, parsed.subagent),
                (Some("ma_cb848a543e3d8e2d"), None, None)
            );
        }
        assert_eq!(
            agent_error_kind_and_detail(parse_outline_ref("ch_12345678:ma_12").unwrap_err()),
            (
                AgentErrorKind::InvalidRef,
                "message anchor must use ma_ followed by 16 hexadecimal characters".to_owned()
            )
        );
    }

    #[test]
    fn outline_ref_accepts_range_or_sub_agent() {
        assert_eq!(
            parse_outline_ref("ch_12345678:m3..m9").unwrap().range,
            Some(parent_range(3, 9))
        );
        assert_eq!(
            parse_outline_ref("ch_12345678:s4").unwrap().subagent,
            Some(4)
        );
    }

    #[test]
    fn within_ref_accepts_outlines_forms() {
        for (reference, range, subagent) in [
            ("ch_12345678", None, None),
            ("ch_12345678:m7", Some(parent_range(7, 7)), None),
            ("ch_12345678:m7..m40", Some(parent_range(7, 40)), None),
            (
                "ch_12345678:m7..",
                Some(ThreadRange::open(Thread::Parent, 7)),
                None,
            ),
            ("ch_12345678:s3", None, Some(3)),
            (
                "ch_12345678:s3:m2..m5",
                Some(ThreadRange::closed(Thread::Subagent(3), 2, 5)),
                None,
            ),
        ] {
            let parsed = parse_within_ref(reference).unwrap();

            assert_eq!(
                (parsed.conversation.as_str(), parsed.range, parsed.subagent),
                ("ch_12345678", range, subagent),
                "within accepts {reference} as outline reads it"
            );
        }
    }

    #[test]
    fn outline_and_within_refs_of_call_name_it_as_read_does() {
        for reference in ["ch_12345678:m7.2", "ch_12345678:s3:m2.1"] {
            let read = parse_read_ref(reference).unwrap();
            for parsed in [parse_outline_ref(reference), parse_within_ref(reference)] {
                let parsed = parsed.unwrap();
                assert_eq!(
                    (parsed.range, parsed.call, parsed.address()),
                    (read.range, read.call, read.address()),
                    "{reference} names the call it names on read"
                );
            }
            assert_eq!(
                read.address().as_deref(),
                reference.strip_prefix("ch_12345678:")
            );
        }
    }

    #[test]
    fn open_ended_ref_names_its_first_message_and_threads_end() {
        for (reference, expected) in [
            ("ch_12345678:m3..", ThreadRange::open(Thread::Parent, 3)),
            (
                "ch_12345678:s4:m10..",
                ThreadRange::open(Thread::Subagent(4), 10),
            ),
        ] {
            for parsed in [parse_read_ref(reference), parse_outline_ref(reference)] {
                assert_eq!(parsed.unwrap().range, Some(expected), "{reference}");
            }
        }
        for hit in ["m3..", "ch_12345678:m3.."] {
            assert_eq!(
                parse_hit_ref(hit).unwrap().range,
                ThreadRange::open(Thread::Parent, 3),
                "{hit}"
            );
        }
        assert_eq!(
            ThreadRange::open(Thread::Subagent(4), 10).to_string(),
            "s4:m10.."
        );
    }

    #[test]
    fn bare_hit_names_reads_conversation() {
        let resolved = ResolvedConversation {
            key: key("project-a", "one.jsonl"),
            reference: AgentConversationRef::from_parts("project-a", "one.jsonl"),
        };
        let resolved_reads = vec![(
            parse_read_ref("ch_12345678:m2..m5").unwrap(),
            resolved.clone(),
        )];

        assert_eq!(hit_conversation(&resolved_reads, None).unwrap(), &resolved);
    }

    #[test]
    fn bare_hit_is_rejected_for_multiple_conversations() {
        let reads = [
            parse_read_ref("ch_12345678:m1..m5").unwrap(),
            parse_read_ref("ch_87654321:m1..m5").unwrap(),
        ];
        let first = ResolvedConversation {
            key: key("project-a", "one.jsonl"),
            reference: AgentConversationRef::from_parts("project-a", "one.jsonl"),
        };
        let second = ResolvedConversation {
            key: key("project-b", "two.jsonl"),
            reference: AgentConversationRef::from_parts("project-b", "two.jsonl"),
        };
        let resolved_reads = vec![(reads[0].clone(), first), (reads[1].clone(), second)];
        let err = hit_conversation(&resolved_reads, None).unwrap_err();
        assert!(err.to_string().contains("bare hit is ambiguous"));
    }
}
