//! Path descriptors, read from the stores that serve them
//! ([docs/patterns/meta.md](https://github.com/StructFS/structfs/blob/main/docs/patterns/meta.md)).
//!
//! Two runtime conventions are the stores' to declare and the runtime's to
//! obey:
//!
//! - **Watchability** (spec 09): a watch may wait on a path whose descriptor
//!   says `blocking: true` and `consuming: false` — whatever the path is
//!   called.
//! - **Determinism class** (spec 12): a transcript records an operation by
//!   its path's `class` — `observation` stays off the transcript and is
//!   served live, an `effect` write's payload is kept only on request, and
//!   `input` (or no class at all) has its reads recorded whole and its
//!   writes as acknowledgement and payload digest.
//!
//! `meta` is a convention, not a reserved name, so only a store the host
//! opted in ([`crate::HostStore::with_meta_lens`]) — or another block,
//! which declares its own paths — is asked. The lens is read on the store a
//! path finally reaches, at `meta/<path there>` (through a sub-tree grant,
//! the grant's base is part of that path). The `/iso` surface describes
//! itself (its `meta` table and the spec 12 class defaults).
//!
//! **Pinning.** While a block is recorded, each descriptor the runtime
//! learns is *pinned*: kept per mount under its template, and written into
//! the transcript as a class record just before the operation it served. A
//! replay learns classes from those records only — never from live meta —
//! so a store whose descriptors drift between runs cannot desynchronize a
//! replay: what was recorded is what is replayed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use structfs_core_store::{path, Error, Path, Value};

use crate::namespace::{LensRoute, WiringTable};
use crate::runtime::RtCtx;

/// A path's determinism class (spec 12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// The world's answer is an input: recorded, and replayed.
    Input,
    /// A write acts on the world: its acknowledgement is recorded, its
    /// payload only when the runtime keeps effect payloads.
    Effect,
    /// Looking without touching: never recorded, served live even under
    /// replay.
    Observation,
}

impl Class {
    fn parse(text: &str) -> Option<Class> {
        match text {
            "input" => Some(Class::Input),
            "effect" => Some(Class::Effect),
            "observation" => Some(Class::Observation),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Class::Input => "input",
            Class::Effect => "effect",
            Class::Observation => "observation",
        }
    }
}

/// What the runtime reads from one descriptor. Fields a descriptor leaves
/// out (or spells with the wrong type) are undeclared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub(crate) blocking: Option<bool>,
    pub(crate) consuming: Option<bool>,
    pub(crate) class: Option<Class>,
    /// What a read of a `blocking` path answers inside a turn when it would
    /// wait (spec 16, *A turn never waits on a declared wait*); `None` is
    /// the default, absent. Not pinned: a replay performs no read.
    pub(crate) expired: Option<Expired>,
    /// Whether the path reads back. A write-only (`readable: false`)
    /// `observation` path is a checkpoint-safe sink (spec 16, *Sinks*).
    /// Not pinned: only the live world's checkpoints ask.
    pub(crate) readable: Option<bool>,
}

/// A descriptor's `expired` field (spec 16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expired {
    /// The read answers absent.
    Absent,
    /// The read fails `deadline_exceeded`.
    DeadlineExceeded,
}

impl Expired {
    fn parse(text: &str) -> Option<Expired> {
        match text {
            "absent" => Some(Expired::Absent),
            "deadline_exceeded" => Some(Expired::DeadlineExceeded),
            _ => None,
        }
    }
}

impl Descriptor {
    /// The answer of a read of `at` that would wait inside a turn.
    pub(crate) fn expired_answer(
        &self,
        at: &Path,
    ) -> Result<Option<structfs_core_store::Record>, Error> {
        match self.expired {
            Some(Expired::DeadlineExceeded) => Err(Error::deadline_exceeded(format!(
                "{at}: a turn never waits on a declared wait"
            ))),
            Some(Expired::Absent) | None => Ok(None),
        }
    }

    /// The descriptor `value` declares, and the template it names (if it
    /// names one); `None` when `value` is not a descriptor map.
    pub(crate) fn from_value(value: &Value) -> Option<(Descriptor, Option<String>)> {
        let Value::Map(map) = value else {
            return None;
        };
        let flag = |key: &str| match map.get(key) {
            Some(Value::Bool(flag)) => Some(*flag),
            _ => None,
        };
        let text = |key: &str| match map.get(key) {
            Some(Value::String(text)) => Some(text.as_str()),
            _ => None,
        };
        Some((
            Descriptor {
                blocking: flag("blocking"),
                consuming: flag("consuming"),
                class: text("class").and_then(Class::parse),
                expired: text("expired").and_then(Expired::parse),
                readable: flag("readable"),
            },
            text("template").map(str::to_string),
        ))
    }

    /// Why a watch may not wait on the path this describes; `None` when
    /// it may (`blocking: true`, `consuming: false`).
    pub(crate) fn unwatchable(&self) -> Option<&'static str> {
        if self.blocking != Some(true) {
            return Some("its meta does not declare it blocking");
        }
        match self.consuming {
            Some(false) => None,
            Some(true) => Some("its meta declares it consuming"),
            None => Some("its meta does not declare it non-consuming"),
        }
    }
}

/// Whether a template component is a placeholder (`{id}`).
pub(crate) fn placeholder(component: &str) -> bool {
    component.len() > 2 && component.starts_with('{') && component.ends_with('}')
}

/// Whether `template` (`tcp/conns/{id}/rx/{max}`) matches `rest`, each
/// placeholder matching any one component.
pub(crate) fn template_matches(template: &str, rest: &[&str]) -> bool {
    // The empty template is the mount's root, and matches only it.
    if template.is_empty() {
        return rest.is_empty();
    }
    let parts: Vec<&str> = template.split('/').collect();
    parts.len() == rest.len()
        && parts
            .iter()
            .zip(rest)
            .all(|(t, c)| placeholder(t) || t == c)
}

/// The most templates one mount pins. Past it a descriptor is not pinned,
/// and (so record and replay agree) not used to classify.
pub(crate) const MAX_TEMPLATES: usize = 256;

/// One mount's pinned descriptors, by template. A path takes the
/// descriptor of the most specific pinned template that matches it (the
/// most literal components; the earliest pinned among equals), so the
/// order pins are looked up in never matters. Which templates are pinned
/// does depend on what was touched first: a pinned template covers every
/// path it matches, so the lens is not asked again for a more specific
/// template beneath it. Overlapping templates must therefore agree; a
/// more specific one that disagrees is honoured only if learned first.
#[derive(Default)]
pub(crate) struct Pins(Vec<(String, Descriptor)>);

impl Pins {
    pub(crate) fn lookup(&self, rest: &Path) -> Option<&Descriptor> {
        let parts: Vec<&str> = rest.iter().collect();
        let literals = |t: &str| t.split('/').filter(|c| !placeholder(c)).count();
        self.0
            .iter()
            .enumerate()
            .filter(|(_, (t, _))| template_matches(t, &parts))
            .max_by_key(|(i, (t, _))| (literals(t), std::cmp::Reverse(*i)))
            .map(|(_, (_, d))| d)
    }

    /// Pin `descriptor` under `template`: `Some(true)` when newly pinned,
    /// `Some(false)` when the template was already pinned (its first
    /// descriptor stands), `None` when the mount is full.
    pub(crate) fn insert(&mut self, template: String, descriptor: Descriptor) -> Option<bool> {
        if self.0.iter().any(|(t, _)| *t == template) {
            return Some(false);
        }
        if self.0.len() >= MAX_TEMPLATES {
            return None;
        }
        self.0.push((template, descriptor));
        Some(true)
    }
}

/// One pinned descriptor, as a transcript's class record holds it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pin {
    /// The namespace mount it belongs to.
    pub(crate) prefix: Path,
    /// The template it was declared for, relative to the mount (a literal
    /// path when the store named none; empty for the mount's root). `None`
    /// for a mount marker, which pins nothing.
    pub(crate) template: Option<String>,
    pub(crate) descriptor: Descriptor,
    /// Whether the mount is a host store, whose classes the transcript
    /// obeys (another block's descriptors serve its watches only).
    pub(crate) host: bool,
}

impl Pin {
    /// The class record: `{"op": "class", "path": <mount>, "template"?,
    /// "class"?, "watch"?, "host"?}`. `template` is absent for a mount
    /// marker, and `""` for the mount's root; `watch` is `true` for a watchable descriptor, or the reason
    /// it is not when that reason is not the default (`"consuming"`,
    /// `"non-consuming"`; absent means it does not declare itself
    /// blocking); `host` appears only as `false`, for another block's
    /// mount.
    pub(crate) fn to_value(&self) -> Value {
        let mut map = std::collections::BTreeMap::from([
            ("op".to_string(), Value::from("class")),
            ("path".to_string(), Value::from(self.prefix.to_string())),
        ]);
        if let Some(template) = &self.template {
            map.insert("template".into(), Value::from(template.as_str()));
        }
        if let Some(class) = self.descriptor.class {
            map.insert("class".into(), Value::from(class.as_str()));
        }
        let watch = match (self.descriptor.blocking, self.descriptor.consuming) {
            (Some(true), Some(false)) => Some(Value::Bool(true)),
            (Some(true), Some(true)) => Some(Value::from("consuming")),
            (Some(true), None) => Some(Value::from("non-consuming")),
            _ => None,
        };
        if let Some(watch) = watch {
            map.insert("watch".into(), watch);
        }
        if !self.host {
            map.insert("host".into(), Value::Bool(false));
        }
        // A sink (a write-only `observation` path, spec 16 *Sinks*) says
        // so, so a run that learned it from the record knows it is one.
        if self.descriptor.class == Some(Class::Observation)
            && self.descriptor.readable == Some(false)
        {
            map.insert("readable".into(), Value::Bool(false));
        }
        Value::Map(map)
    }

    /// A class record's pin; `None` when it is malformed.
    pub(crate) fn from_value(value: &Value) -> Option<Pin> {
        let text = |key: &str| match value.get(&Path::parse(key).ok()?) {
            Some(Value::String(text)) => Some(text.clone()),
            _ => None,
        };
        let prefix = Path::parse(&text("path")?).ok()?;
        let (blocking, consuming) = match value.get(&path!("watch")) {
            None => (None, None),
            Some(Value::Bool(true)) => (Some(true), Some(false)),
            Some(Value::String(reason)) if reason == "consuming" => (Some(true), Some(true)),
            Some(Value::String(reason)) if reason == "non-consuming" => (Some(true), None),
            Some(_) => return None,
        };
        let class = match text("class") {
            Some(class) => Some(Class::parse(&class)?),
            None => None,
        };
        Some(Pin {
            prefix,
            template: text("template"),
            descriptor: Descriptor {
                blocking,
                consuming,
                class,
                expired: None,
                readable: match value.get(&path!("readable")) {
                    Some(Value::Bool(false)) => Some(false),
                    _ => None,
                },
            },
            host: value.get(&path!("host")) != Some(&Value::Bool(false)),
        })
    }
}

/// How the lens learns descriptors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Read live, pin for the cache; no transcript.
    Live,
    /// Read live, pin, and queue each pin for the transcript.
    Recording,
    /// Pins only — from the transcript's class records; nothing live.
    Replaying,
}

/// What a lookup found.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Described {
    /// Nothing is wired at the path.
    Unrouted,
    /// The mount serves no meta lens: not opted in, or its `meta` does not
    /// read as a map.
    NoLens,
    /// The lens describes nothing there (or, replaying, nothing was pinned).
    Undescribed,
    /// A descriptor; `pinned` when it is pinned (always, but past
    /// [`MAX_TEMPLATES`]).
    Found {
        descriptor: Descriptor,
        pinned: bool,
    },
}

/// The most paths one mount remembers as undescribed. Past it, a path its
/// lens does not describe is asked again on each operation (the answer is
/// `input` either way).
pub(crate) const MAX_UNDESCRIBED: usize = 1024;

/// What the runtime has learned about one mount's meta lens.
#[derive(Default)]
struct MountMeta {
    /// Whether the mount's `meta` reads as a map (probed once; a permanent
    /// refusal counts as no).
    serves: Option<bool>,
    pins: Pins,
    /// Paths (relative to the mount) its lens answered with no descriptor,
    /// or refused for good: not asked again. Nothing is pinned for them —
    /// an undescribed path is `input` whether remembered or not, so a
    /// replay, which reads no lens, still agrees.
    undescribed: std::collections::HashSet<Path>,
    /// Whether the mount is a host store (its pins classify operations).
    host: bool,
}

struct LensState {
    mode: Mode,
    mounts: HashMap<Path, MountMeta>,
    /// Pins learned while recording, not yet on the transcript.
    pending: Vec<Pin>,
}

/// Whether a refusal will stand: a store that refuses its `meta` for one of
/// these will refuse it again.
fn permanent(error: &Error) -> bool {
    !matches!(
        crate::protocol::ErrorKind::of(error).label(),
        "overloaded" | "deadline_exceeded" | "cancelled" | "resource_limit" | "other"
    )
}

/// A block namespace's view of its mounts' meta lenses, and the routing
/// they (and watches) are read through.
pub(crate) struct MetaLens {
    ctx: Arc<RtCtx>,
    client: structfs_service::Client,
    context: structfs_service::CallContext,
    wiring: Arc<WiringTable>,
    state: Mutex<LensState>,
}

impl MetaLens {
    pub(crate) fn new(
        ctx: Arc<RtCtx>,
        client: structfs_service::Client,
        context: structfs_service::CallContext,
        wiring: Arc<WiringTable>,
        mode: Mode,
    ) -> Self {
        Self {
            ctx,
            client,
            context,
            wiring,
            state: Mutex::new(LensState {
                mode,
                mounts: HashMap::new(),
                pending: Vec::new(),
            }),
        }
    }

    /// The namespace's routing, under the block's call context.
    pub(crate) fn client(&self) -> structfs_service::Client {
        self.client.with_context(self.context.clone())
    }

    pub(crate) fn wiring(&self) -> &WiringTable {
        &self.wiring
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LensState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Switch how descriptors are learned (a seek's handoff goes live).
    pub(crate) fn set_mode(&self, mode: Mode) {
        self.state().mode = mode;
    }

    /// Pins learned while recording since the last call, in order.
    pub(crate) fn take_pending(&self) -> Vec<Pin> {
        std::mem::take(&mut self.state().pending)
    }

    /// Adopt a pin from a replayed class record.
    pub(crate) fn adopt(&self, pin: Pin) {
        let mut state = self.state();
        let mount = state.mounts.entry(pin.prefix).or_default();
        mount.host = pin.host;
        // A marker (no template) only says the mount exists.
        if let Some(template) = pin.template {
            mount.pins.insert(template, pin.descriptor);
        }
    }

    /// The class the transcript obeys for `at` when it is known without
    /// reading any store: replaying, from the transcript's pins alone;
    /// recording, when nothing is wired there, the path routes to another
    /// block or to a store with no lens, a pinned template covers it, or
    /// its lens already answered that it describes nothing there.
    /// `Some(None)` — record whole. `None` when only the live lens can say
    /// ([`Self::read_class`]).
    pub(crate) fn known_class(&self, at: &Path) -> Option<Option<Class>> {
        if self.state().mode == Mode::Replaying {
            return Some(self.lookup_pinned(at).and_then(|d| d.class));
        }
        let Some(route) = self.wiring.lens_route(at) else {
            return Some(None);
        };
        // Before deciding anything: a replay must know this mount existed,
        // even one that is never classified (another block's), or its
        // paths would take an enclosing mount's pins.
        self.touch(&route);
        if !route.to_host() || !route.lensed() {
            return Some(None);
        }
        match self.cached(&route)? {
            Described::Found { descriptor, .. } => Some(descriptor.class),
            _ => Some(None),
        }
    }

    /// The class `at`'s live lens declares, pinned as it is learned (so
    /// the replay will know it); `None` — record whole — when it declares
    /// none, or its descriptor could not be pinned.
    pub(crate) async fn read_class(&self, at: &Path) -> Option<Class> {
        match self.describe(at).await {
            Described::Found {
                descriptor,
                pinned: true,
            } => descriptor.class,
            _ => None,
        }
    }

    /// The pinned descriptor of `at`, by the longest pinned mount prefix
    /// above it — nothing live, not even the wiring, so a replay with the
    /// mount absent knows what the recording knew. Only a host-store
    /// mount's pins classify operations; beneath another block's mount
    /// nothing does.
    fn lookup_pinned(&self, at: &Path) -> Option<Descriptor> {
        let state = self.state();
        let (_, mount, rest) = state
            .mounts
            .iter()
            .filter_map(|(prefix, mount)| Some((prefix.len(), mount, at.strip_prefix(prefix)?)))
            .max_by_key(|(len, ..)| *len)?;
        if !mount.host {
            return None;
        }
        mount.pins.lookup(&rest).cloned()
    }

    /// The descriptor of `at`, pinned or read live, **changing nothing**:
    /// nothing is pinned, cached or noted for the transcript. What an
    /// observation turn decides by (spec 16), so a viewer never changes
    /// what a recording pins. Replaying, only pins answer.
    pub(crate) async fn peek(&self, at: &Path) -> Option<Descriptor> {
        let route = self.wiring.lens_route(at)?;
        if !route.lensed() {
            return None;
        }
        match self.cached(&route) {
            Some(Described::Found { descriptor, .. }) => return Some(descriptor),
            Some(_) => return None,
            None => {}
        }
        if self.state().mode == Mode::Replaying {
            return None;
        }
        let client = route.client(&self.ctx).with_context(self.context.clone());
        let found = client.read(&path!("meta").join(&route.rest)).await.ok()??;
        Descriptor::from_value(found.as_value()?).map(|(descriptor, _)| descriptor)
    }

    /// The pinned descriptor of `at`, consulting no store: what a seek's
    /// handoff re-validates re-armed watches against.
    pub(crate) fn pinned(&self, at: &Path) -> Described {
        let Some(route) = self.wiring.lens_route(at) else {
            return Described::Unrouted;
        };
        if !route.lensed() {
            return Described::NoLens;
        }
        self.cached(&route).unwrap_or(Described::Undescribed)
    }

    /// The first time a mount is consulted while recording, note it; and
    /// when another mount encloses it, pin a marker for it (a record with
    /// no template, which matches nothing): a replay then knows the mount
    /// existed, and never classifies its paths by the enclosing mount's
    /// pins. A mount nothing encloses needs no marker — its own pins
    /// declare it, and with none its paths are `input` either way.
    fn touch(&self, route: &LensRoute) {
        let mut state = self.state();
        if state.mode != Mode::Recording || state.mounts.contains_key(&route.prefix) {
            return;
        }
        let host = route.to_host();
        state.mounts.insert(
            route.prefix.clone(),
            MountMeta {
                host,
                ..MountMeta::default()
            },
        );
        let enclosed = self
            .wiring
            .prefixes()
            .any(|p| p.len() < route.prefix.len() && route.prefix.strip_prefix(p).is_some());
        if !enclosed {
            return;
        }
        state.pending.push(Pin {
            prefix: route.prefix.clone(),
            template: None,
            descriptor: Descriptor {
                blocking: None,
                consuming: None,
                class: None,
                expired: None,
                readable: None,
            },
            host,
        });
    }

    /// What the mount's cache already says about `route`, if anything.
    fn cached(&self, route: &LensRoute) -> Option<Described> {
        let state = self.state();
        let mount = state.mounts.get(&route.prefix)?;
        if mount.serves == Some(false) {
            return Some(Described::NoLens);
        }
        match mount.pins.lookup(&route.local) {
            Some(d) => Some(Described::Found {
                descriptor: d.clone(),
                pinned: true,
            }),
            None if mount.undescribed.contains(&route.local) => Some(Described::Undescribed),
            None => None,
        }
    }

    /// Remember that `route`'s lens describes nothing there (bounded by
    /// [`MAX_UNDESCRIBED`]); the answer.
    fn undescribed(&self, route: &LensRoute) -> Described {
        let mut state = self.state();
        let mount = state.mounts.entry(route.prefix.clone()).or_default();
        if mount.undescribed.len() < MAX_UNDESCRIBED {
            mount.undescribed.insert(route.local.clone());
        }
        Described::Undescribed
    }

    /// The descriptor `at` (a namespace path beneath a wired mount)
    /// declares. Pinned descriptors answer first; replaying, nothing else
    /// does. Otherwise the target's lens is read at `meta/<rest>` (after
    /// one probe of its `meta` per mount) and the answer pinned under the
    /// template it names — or its own path when it names none, or names
    /// one that does not match it.
    pub(crate) async fn describe(&self, at: &Path) -> Described {
        let Some(route) = self.wiring.lens_route(at) else {
            return Described::Unrouted;
        };
        self.touch(&route);
        if !route.lensed() {
            return Described::NoLens;
        }
        if let Some(found) = self.cached(&route) {
            return found;
        }
        let (mode, serves) = {
            let state = self.state();
            let serves = state.mounts.get(&route.prefix).and_then(|m| m.serves);
            (state.mode, serves)
        };
        if mode == Mode::Replaying {
            return Described::Undescribed;
        }
        let client = route.client(&self.ctx).with_context(self.context.clone());
        if serves.is_none() {
            let serves = match client.read(&path!("meta")).await {
                Ok(found) => matches!(
                    found.and_then(|r| r.as_value().cloned()),
                    Some(Value::Map(_))
                ),
                Err(error) if permanent(&error) => false,
                // The mount may answer later.
                Err(_) => return Described::Undescribed,
            };
            self.state()
                .mounts
                .entry(route.prefix.clone())
                .or_default()
                .serves = Some(serves);
            if !serves {
                return Described::NoLens;
            }
        }
        // No descriptor, or a refusal that will stand, is remembered; a
        // transient refusal is asked again next time.
        let found = match client.read(&path!("meta").join(&route.rest)).await {
            Ok(Some(found)) => found,
            Ok(None) => return self.undescribed(&route),
            Err(error) if permanent(&error) => return self.undescribed(&route),
            Err(_) => return Described::Undescribed,
        };
        let Some((descriptor, template)) = found.as_value().and_then(Descriptor::from_value) else {
            return self.undescribed(&route);
        };
        // Pinned relative to the mount: a template in the store's terms
        // loses the grant base it matched (`tcp/conns/{id}/ready` through a
        // grant of `tcp` is the mount's `conns/{id}/ready`).
        let parts: Vec<&str> = route.rest.iter().collect();
        let base = route.rest.len() - route.local.len();
        let template = template
            .filter(|t| template_matches(t, &parts))
            .map(|t| t.split('/').skip(base).collect::<Vec<_>>().join("/"))
            .unwrap_or_else(|| route.local.to_string());
        // The mount's root pins under the empty template, which matches it
        // alone.
        let pinned = {
            let mut state = self.state();
            let mount = state.mounts.entry(route.prefix.clone()).or_default();
            mount.host = route.to_host();
            let pinned = mount.pins.insert(template.clone(), descriptor.clone());
            if pinned == Some(true) && state.mode == Mode::Recording {
                state.pending.push(Pin {
                    prefix: route.prefix.clone(),
                    template: Some(template),
                    descriptor: descriptor.clone(),
                    host: route.to_host(),
                });
            }
            pinned.is_some()
        };
        Described::Found { descriptor, pinned }
    }
}

/// The spec 12 class of an operation on `rel` beneath `/iso`, where it is
/// not `input`: the writes that leave the block (`effect`). The surface
/// declares no `observation` path.
pub(crate) fn iso_class(rel: &Path) -> Option<Class> {
    let parts: Vec<&str> = rel.iter().collect();
    match parts.as_slice() {
        ["stdio", "stdout" | "stderr"]
        | ["console", "tx" | "err"]
        | ["log", _]
        | ["shutdown", "complete"]
        | ["self", "interface"]
        | ["server", "responses", _] => Some(Class::Effect),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Semantics F16: a sink's class record says it is write-only, so a run
    /// that learned the descriptor from the record knows it is a sink.
    #[test]
    fn a_sinks_class_record_keeps_its_readability() {
        let pin = Pin {
            prefix: path!("services/sink"),
            template: Some("log".to_string()),
            descriptor: Descriptor {
                blocking: None,
                consuming: None,
                class: Some(Class::Observation),
                expired: None,
                readable: Some(false),
            },
            host: true,
        };
        let back = Pin::from_value(&pin.to_value()).unwrap();
        assert_eq!(back.descriptor.readable, Some(false));
        // Any other path's record is as before.
        let plain = Pin {
            descriptor: Descriptor {
                class: Some(Class::Input),
                ..pin.descriptor.clone()
            },
            ..pin
        };
        assert_eq!(plain.to_value().get(&path!("readable")), None);
    }

    fn map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn descriptors_declare_watchability_and_class() {
        let (watchable, template) = Descriptor::from_value(&map(&[
            ("blocking", Value::Bool(true)),
            ("consuming", Value::Bool(false)),
            ("class", Value::from("input")),
            ("template", Value::from("a/{id}/ready")),
        ]))
        .unwrap();
        assert_eq!(watchable.unwatchable(), None);
        assert_eq!(watchable.class, Some(Class::Input));
        assert_eq!(template.as_deref(), Some("a/{id}/ready"));

        let refused = |fields: &[(&str, Value)]| {
            Descriptor::from_value(&map(fields))
                .unwrap()
                .0
                .unwatchable()
                .unwrap()
        };
        assert!(refused(&[("consuming", Value::Bool(false))]).contains("blocking"));
        assert!(refused(&[("blocking", Value::from("yes"))]).contains("blocking"));
        assert!(refused(&[
            ("blocking", Value::Bool(true)),
            ("consuming", Value::Bool(true))
        ])
        .contains("declares it consuming"));
        assert!(refused(&[("blocking", Value::Bool(true))]).contains("non-consuming"));

        for (text, class) in [
            ("effect", Some(Class::Effect)),
            ("observation", Some(Class::Observation)),
            ("bogus", None),
        ] {
            let (descriptor, _) =
                Descriptor::from_value(&map(&[("class", Value::from(text))])).unwrap();
            assert_eq!(descriptor.class, class, "{text}");
        }
        assert!(Descriptor::from_value(&Value::from("not a map")).is_none());
    }

    #[test]
    fn pins_round_trip_through_compact_class_records() {
        let flags = |blocking, consuming| Descriptor {
            blocking,
            consuming,
            class: None,
            expired: None,
            readable: None,
        };
        // What a record keeps reproduces the class and the exact reason a
        // watch would be refused.
        for (descriptor, host) in [
            (
                Descriptor {
                    class: Some(Class::Input),
                    ..flags(Some(true), Some(false))
                },
                true,
            ),
            (
                Descriptor {
                    class: Some(Class::Observation),
                    ..flags(None, None)
                },
                false,
            ),
            (flags(Some(true), Some(true)), true),
            (flags(Some(true), None), true),
            (
                Descriptor {
                    class: Some(Class::Effect),
                    ..flags(Some(false), Some(true))
                },
                true,
            ),
        ] {
            let pin = Pin {
                prefix: path!("services/network"),
                template: Some("tcp/conns/{id}/tx".to_string()),
                descriptor,
                host,
            };
            let back = Pin::from_value(&pin.to_value()).unwrap();
            assert_eq!(back.prefix, pin.prefix);
            assert_eq!(back.template, pin.template);
            assert_eq!(back.host, pin.host);
            assert_eq!(back.descriptor.class, pin.descriptor.class);
            assert_eq!(back.descriptor.unwatchable(), pin.descriptor.unwatchable());
        }
        // Compact: no descriptor fields beyond what matters; `host` only
        // when false; a marker has no template.
        let marker = Pin {
            prefix: path!("svc/peer"),
            template: None,
            descriptor: flags(None, None),
            host: false,
        };
        assert_eq!(
            marker.to_value(),
            map(&[
                ("op", Value::from("class")),
                ("path", Value::from("svc/peer")),
                ("host", Value::Bool(false)),
            ])
        );
        assert_eq!(Pin::from_value(&marker.to_value()), Some(marker));
        assert_eq!(Pin::from_value(&Value::Null), None);
        assert_eq!(
            Pin::from_value(&map(&[("template", Value::from("a"))])),
            None
        );
        assert_eq!(
            Pin::from_value(&map(&[
                ("path", Value::from("a")),
                ("watch", Value::from("bogus"))
            ])),
            None
        );
        assert_eq!(
            Pin::from_value(&map(&[
                ("path", Value::from("a")),
                ("class", Value::from("bogus"))
            ])),
            None
        );
    }

    fn input() -> Descriptor {
        Descriptor {
            blocking: None,
            consuming: None,
            class: Some(Class::Input),
            expired: None,
            readable: None,
        }
    }

    fn effect() -> Descriptor {
        Descriptor {
            class: Some(Class::Effect),
            ..input()
        }
    }

    #[test]
    fn pins_match_by_template_most_specific_first() {
        let at = |text: &str| Path::parse(text).unwrap();
        // Either pinning order gives the literal template the literal path.
        for order in [[0, 1], [1, 0]] {
            let mut pins = Pins::default();
            let entries = [("resolve/{name}", input()), ("resolve/static", effect())];
            for i in order {
                let (t, d) = entries[i].clone();
                assert_eq!(pins.insert(t.to_string(), d), Some(true));
            }
            assert_eq!(pins.lookup(&at("resolve/static")), Some(&effect()));
            assert_eq!(pins.lookup(&at("resolve/web")), Some(&input()));
            assert_eq!(pins.lookup(&at("resolve/web/ready")), None);
        }
        // A template is pinned once; its first descriptor stands.
        let mut pins = Pins::default();
        assert_eq!(pins.insert("a/{id}".into(), input()), Some(true));
        assert_eq!(pins.insert("a/{id}".into(), effect()), Some(false));
        assert_eq!(pins.lookup(&at("a/7")), Some(&input()));

        assert!(template_matches("time/after/{ms}", &["time", "after", "5"]));
        assert!(!template_matches("time/after/{ms}", &["time", "after"]));
        // The empty template is the root, and only the root.
        assert!(template_matches("", &[]));
        assert!(!template_matches("", &["a"]));
        let mut pins = Pins::default();
        assert_eq!(pins.insert(String::new(), input()), Some(true));
        assert_eq!(pins.lookup(&path!("")), Some(&input()));
        assert_eq!(pins.lookup(&path!("a")), None);
        assert!(!template_matches("time/{}", &["time", "x"]));
    }

    #[test]
    fn a_mount_pins_at_most_max_templates() {
        let mut pins = Pins::default();
        for i in 0..MAX_TEMPLATES {
            assert_eq!(pins.insert(format!("literal{i}"), input()), Some(true));
        }
        assert_eq!(pins.insert("one/more".into(), effect()), None);
        // A pinned template is still pinned at the cap.
        assert_eq!(pins.insert("literal3".into(), effect()), Some(false));
        assert_eq!(pins.lookup(&path!("one/more")), None);
        assert_eq!(pins.lookup(&path!("literal3")), Some(&input()));
        // One template covers every name, so names never fill the cap.
        let mut pins = Pins::default();
        assert_eq!(pins.insert("resolve/{name}".into(), input()), Some(true));
        for name in 0..1000 {
            let at = Path::parse(&format!("resolve/host{name}")).unwrap();
            assert_eq!(pins.lookup(&at), Some(&input()));
        }
    }

    #[test]
    fn transient_refusals_are_not_remembered() {
        assert!(permanent(&Error::permission_denied("no")));
        assert!(permanent(&Error::not_found(path!("meta"))));
        assert!(!permanent(&Error::overloaded("busy")));
        assert!(!permanent(&Error::deadline_exceeded("late")));
    }

    #[test]
    fn iso_effects_are_the_writes_that_leave_the_block() {
        for effect in [
            "stdio/stdout",
            "stdio/stderr",
            "console/tx",
            "console/err",
            "log/info",
            "shutdown/complete",
            "self/interface",
            "server/responses/3",
        ] {
            assert_eq!(
                iso_class(&Path::parse(effect).unwrap()),
                Some(Class::Effect),
                "{effect}"
            );
        }
        for input in [
            "time/now",
            "server/requests",
            "watches",
            "stdio/stdin",
            "console/rx/16",
            "console/ready",
            "console/tty",
            // Read and written, as the network's `options/{key}` and
            // `interest` are: an input, recorded whole either way.
            "console/tty/mode",
            "console/tty/size/changed/0",
        ] {
            assert_eq!(iso_class(&Path::parse(input).unwrap()), None, "{input}");
        }
    }

    /// Spec 16: a descriptor may say what an expired wait answers inside a
    /// turn; anything but `deadline_exceeded` answers absent.
    #[test]
    fn descriptors_declare_what_an_expired_wait_answers() {
        let at = path!("jobs/1/wait");
        let expired = |spelled: Value| {
            let value = map(&[("blocking", Value::Bool(true)), ("expired", spelled)]);
            Descriptor::from_value(&value).unwrap().0
        };
        let deadline = expired(Value::from("deadline_exceeded"));
        assert_eq!(deadline.expired, Some(Expired::DeadlineExceeded));
        assert!(matches!(
            deadline.expired_answer(&at),
            Err(Error::DeadlineExceeded { .. })
        ));
        let absent = expired(Value::from("absent"));
        assert_eq!(absent.expired, Some(Expired::Absent));
        assert!(absent.expired_answer(&at).unwrap().is_none());
        let unknown = expired(Value::from("later"));
        assert_eq!(unknown.expired, None);
        assert!(unknown.expired_answer(&at).unwrap().is_none());
    }
}
