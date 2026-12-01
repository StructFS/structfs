//! The management store
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *The Management Store*; spec 08: the management API is StructFS).
//!
//! ```text
//! <management store>/
//! ├── instances/                   the spawn HandleStore (spec 09)
//! │   └── outstanding/<i>/         one instance
//! │       ├── store/…              the public Block's store (not listed)
//! │       ├── wait                 park until terminal (not listed)
//! │       ├── paused               bool, or "pending": the management hold
//! │       ├── endpoints            {store: <path>}: unlisted paths, as strings
//! │       └── blocks/<b>/
//! │           ├── turn             {status, held, unit | run_driven, stamp?, turns, wake?, step?}
//! │           └── step             write {"budget": n}: one turn
//! └── meta                         path descriptors
//! ```
//!
//! `<b>` is the Block's transcript key as one component
//! (`PathComponent::encode`). References are relative to the store's root,
//! so they stay valid wherever it is mounted.
//!
//! Checkpoints, pages, blobs, restore (`write instances {"from": …}`),
//! `accept`, `checkpointable` and observation (`blocks/<b>/observe`) are
//! later stages: those paths are not routed yet.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};

use structfs_core_store::{
    path, DetachedFuture, DetachedReader, DetachedWriter, Error, Path, PathComponent, Record,
    Reference, Value,
};

use crate::namespace::HostStore;
use crate::spawn::ProcStore;

/// Where the spawn collection is mounted.
pub(crate) const INSTANCES: &str = "instances";

/// The runtime's management store (`Runtime::management_store`): a
/// detached store whose `instances` collection spawns and drives
/// assemblies. Clones share one store.
#[derive(Clone)]
pub struct ManagementStore {
    inner: Arc<ProcStore>,
}

impl ManagementStore {
    pub(crate) fn new(instances: ProcStore) -> Self {
        Self {
            inner: Arc::new(instances),
        }
    }

    /// Offer `imports` to every assembly spawned through this store: a
    /// definition that declares an import of one of these names is bound to
    /// it (the management surface has no namespace to grant from). To wire
    /// this store into its own instances, offer [`Self::host_store`].
    pub fn with_imports(self, imports: HashMap<String, HostStore>) -> Self {
        self.inner.protocol().set_host_imports(imports);
        self
    }

    /// This store as a [`HostStore`] for an assembly's imports. It holds the
    /// store weakly, so an instance spawned through the store can be wired
    /// to it without keeping it alive; once the store is dropped, its
    /// operations fail `overloaded`.
    pub fn host_store(&self) -> HostStore {
        crate::namespace::async_host_store(WeakManagement(Arc::downgrade(&self.inner)))
    }
}

fn ready<T: Send + 'static>(result: Result<T, Error>) -> DetachedFuture<T> {
    Box::pin(async move { result })
}

/// Prefix every Reference in `value` with `instances/`: the spawn
/// collection mints them relative to its own root.
fn rebase(value: &mut Value) {
    if let Some(mut link) = Reference::from_value(value) {
        link.path = format!("{INSTANCES}/{}", link.path);
        *value = link.to_value();
        return;
    }
    match value {
        Value::Map(map) => map.values_mut().for_each(rebase),
        Value::Array(items) => items.iter_mut().for_each(rebase),
        _ => {}
    }
}

/// Whether `at` is beneath a handle's `store/`: working traffic, passed
/// through untouched.
fn working(at: &Path) -> bool {
    at.len() >= 3 && &at[0] == "outstanding" && &at[2] == "store"
}

fn read(instances: &ProcStore, from: &Path) -> DetachedFuture<Option<Record>> {
    let Some(first) = from.iter().next() else {
        return ready(Ok(Some(Record::parsed(root()))));
    };
    let rest = from.slice(1, from.len());
    match first {
        INSTANCES => {
            let pass = working(&rest);
            let read = instances.read_as(&Default::default(), &rest);
            // A Reference's own `path`, read on its own, is rebased too.
            let parent = (!pass && rest.len() > 1 && &rest[rest.len() - 1] == "path")
                .then(|| instances.read_as(&Default::default(), &rest.slice(0, rest.len() - 1)));
            Box::pin(async move {
                Ok(match read.await? {
                    Some(Record::Parsed(mut value)) if !pass => {
                        let link = match parent {
                            Some(parent) => parent
                                .await?
                                .and_then(|r| r.as_value().and_then(Reference::from_value)),
                            None => None,
                        };
                        match (link, &value) {
                            (Some(link), Value::String(path)) if *path == link.path => {
                                value = Value::String(format!("{INSTANCES}/{path}"));
                            }
                            _ => rebase(&mut value),
                        }
                        Some(Record::Parsed(value))
                    }
                    other => other,
                })
            })
        }
        "meta" => ready(Ok(read_meta(&rest).map(Record::parsed))),
        _ => ready(Ok(None)),
    }
}

fn write(instances: &ProcStore, to: &Path, data: Record) -> DetachedFuture<Path> {
    match to.iter().next() {
        Some(INSTANCES) => {
            let write = instances.write_as(&Default::default(), &to.slice(1, to.len()), data);
            Box::pin(async move { Ok(path!("instances").join(&write.await?)) })
        }
        Some("meta") => ready(Err(Error::permission_denied("meta is read-only"))),
        Some(_) => ready(Err(Error::not_found(to.clone()))),
        None => ready(Err(Error::permission_denied(
            "the management store's root is not writable; spawn through 'instances'",
        ))),
    }
}

/// The root: its children, as References.
fn root() -> Value {
    Value::Map(BTreeMap::from([
        (INSTANCES.to_string(), Reference::new(INSTANCES).to_value()),
        ("meta".to_string(), Reference::new("meta").to_value()),
    ]))
}

impl DetachedReader for ManagementStore {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        read(&self.inner, from)
    }
}

impl DetachedWriter for ManagementStore {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        write(&self.inner, to, data)
    }
}

/// [`ManagementStore::host_store`]: the store, held weakly.
struct WeakManagement(Weak<ProcStore>);

impl WeakManagement {
    fn upgrade(&self) -> Result<Arc<ProcStore>, Error> {
        self.0
            .upgrade()
            .ok_or_else(|| Error::overloaded("the management store is gone"))
    }
}

impl DetachedReader for WeakManagement {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        match self.upgrade() {
            Ok(instances) => read(&instances, from),
            Err(error) => ready(Err(error)),
        }
    }
}

impl DetachedWriter for WeakManagement {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        match self.upgrade() {
            Ok(instances) => write(&instances, to, data),
            Err(error) => ready(Err(error)),
        }
    }
}

// === An instance's management paths ===

/// A step's payload, also what `blocks/<b>/step` reads as (a write-only
/// path reads as its schema).
const STEP_ACCEPTS: &str = "{\"budget\": n}: one ordinary turn of n units (a positive integer)";

/// A Block's name beneath `blocks`: its transcript key as one component.
pub(crate) fn block_name(key: &str) -> String {
    PathComponent::encode(key).to_string()
}

/// The handle's own read, `outstanding/<id>` relative to the spawn
/// collection: its status, `paused`, `blocks` and `endpoints`.
pub(crate) fn handle_value(status: Value, holds: &crate::hold::Holds, id: u64) -> Value {
    let Value::Map(mut map) = status else {
        return status;
    };
    map.insert("paused".to_string(), holds.paused_value());
    map.insert(
        "blocks".to_string(),
        Reference::new(format!("outstanding/{id}/blocks")).to_value(),
    );
    // Reads with effects are never listed as References: named as strings.
    map.insert(
        "endpoints".to_string(),
        Value::Map(BTreeMap::from([(
            "store".to_string(),
            Value::String(format!("{INSTANCES}/outstanding/{id}/store")),
        )])),
    );
    Value::Map(map)
}

/// A read beneath a handle on the management surface (`sub` relative to
/// the handle, not `store/…` or `wait`): `None` when `sub` names no
/// management path, so the caller navigates the handle's value.
pub(crate) fn read_handle(
    holds: &crate::hold::Holds,
    id: u64,
    sub: &Path,
) -> Option<Option<Value>> {
    let parts: Vec<&str> = sub.iter().collect();
    match parts.as_slice() {
        ["paused", rest @ ..] => Some(navigate(holds.paused_value(), rest)),
        ["blocks"] => Some(Some(Value::Map(
            holds
                .block_keys()
                .iter()
                .map(|key| {
                    let name = block_name(key);
                    let link = Reference::new(format!("outstanding/{id}/blocks/{name}"));
                    (name, link.to_value())
                })
                .collect(),
        ))),
        ["blocks", name, rest @ ..] => {
            let key = PathComponent::key_of(name)?.into_owned();
            let turn = holds.turn_value(&key)?;
            let at = format!("outstanding/{id}/blocks/{name}");
            Some(match rest {
                [] => Some(Value::Map(BTreeMap::from([
                    (
                        "turn".to_string(),
                        Reference::new(format!("{at}/turn")).to_value(),
                    ),
                    (
                        "step".to_string(),
                        Reference::new(format!("{at}/step")).to_value(),
                    ),
                ]))),
                ["turn", rest @ ..] => navigate(turn, rest),
                ["step", rest @ ..] => navigate(step_schema(), rest),
                _ => None,
            })
        }
        _ => None,
    }
}

fn navigate(value: Value, rest: &[&str]) -> Option<Value> {
    if rest.is_empty() {
        return Some(value);
    }
    let at = Path::from_components(rest.iter().map(|c| c.to_string()).collect());
    value.get(&at).cloned()
}

/// A write beneath a handle on the management surface. `None` when `sub`
/// names no management path.
pub(crate) async fn write_handle(
    holds: &Arc<crate::hold::Holds>,
    sub: &Path,
    value: Value,
    cancel: &structfs_service::handles::CancelToken,
) -> Option<Result<Path, Error>> {
    let parts: Vec<&str> = sub.iter().collect();
    Some(match parts.as_slice() {
        ["paused"] => match value {
            Value::Bool(paused) => holds.set_paused(paused, cancel).await.map(|()| sub.clone()),
            // Null deletes: the management hold is released.
            Value::Null => holds.set_paused(false, cancel).await.map(|()| sub.clone()),
            other => Err(Error::invalid_argument(format!(
                "paused takes a boolean, not {other:?}"
            ))),
        },
        ["blocks", name, verb @ ("turn" | "step")] => {
            let Some(key) = PathComponent::key_of(name).map(|key| key.into_owned()) else {
                return Some(Err(Error::invalid_argument(format!(
                    "'{name}' spells no block name"
                ))));
            };
            if holds.turn_value(&key).is_none() {
                return Some(Err(Error::not_found(sub.clone())));
            }
            let turn = Path::from_components(vec![
                "blocks".to_string(),
                name.to_string(),
                "turn".to_string(),
            ]);
            match *verb {
                "turn" => match resume_request(&value) {
                    Ok(()) => holds.resume(&key).map(|()| turn),
                    Err(error) => Err(error),
                },
                _ => match step_budget(&value) {
                    Ok(budget) => holds.request_step(&key, budget).await.map(|()| turn),
                    Err(error) => Err(error),
                },
            }
        }
        _ => return None,
    })
}

/// `{"resume": true}` (or Null: deleting the stop hold).
fn resume_request(value: &Value) -> Result<(), Error> {
    match value {
        Value::Null => Ok(()),
        Value::Map(map) if map.len() == 1 && map.get("resume") == Some(&Value::Bool(true)) => {
            Ok(())
        }
        other => Err(Error::invalid_argument(format!(
            "turn takes {{\"resume\": true}}, not {other:?}"
        ))),
    }
}

/// `{"budget": n}`, n a positive integer: only the runtime calls `turn(0)`.
fn step_budget(value: &Value) -> Result<u64, Error> {
    let budget = match value {
        Value::Map(map) if map.len() == 1 => match map.get("budget") {
            Some(Value::Integer(n)) if *n > 0 => Some(*n as u64),
            Some(Value::Unsigned(n)) if *n > 0 && i64::try_from(*n).is_ok() => Some(*n),
            _ => None,
        },
        _ => None,
    };
    budget
        .ok_or_else(|| Error::invalid_argument(format!("step takes {STEP_ACCEPTS}; got {value:?}")))
}

// === Self-description ===

/// One path template the store serves, and its descriptor.
struct Template {
    path: &'static str,
    readable: bool,
    writable: bool,
    blocking: bool,
    /// Declared only where reads and writes share it: a path whose writes
    /// must be recorded (a hold-taking write's acknowledgement) declares
    /// none, so its reads are recorded too.
    class: Option<&'static str>,
    description: &'static str,
    accepts: Option<&'static str>,
    returns: Option<&'static str>,
}

const fn node(
    path: &'static str,
    class: Option<&'static str>,
    description: &'static str,
) -> Template {
    Template {
        path,
        readable: true,
        writable: false,
        blocking: false,
        class,
        description,
        accepts: None,
        returns: None,
    }
}

const OBSERVATION: Option<&str> = Some("observation");

const TEMPLATES: &[Template] = &[
    Template {
        writable: true,
        accepts: Some("an assembly definition, or {definition, grants}"),
        returns: Some("instances/outstanding/{id}"),
        ..node(
            "instances",
            None,
            "Spawned instances: write a definition to spawn one; reads list them",
        )
    },
    node("instances/outstanding", OBSERVATION, "The live instances"),
    Template {
        writable: true,
        accepts: Some("null: shut the instance down and release the handle"),
        ..node(
            "instances/outstanding/{id}",
            None,
            "One instance: {name, state, code, paused, blocks, endpoints}",
        )
    },
    Template {
        blocking: true,
        ..node(
            "instances/outstanding/{id}/wait",
            None,
            "Park until the instance's public Block is terminal; its status",
        )
    },
    Template {
        writable: true,
        ..node(
            "instances/outstanding/{id}/store",
            None,
            "The public Block's store: reads and writes are Requests to it",
        )
    },
    Template {
        writable: true,
        accepts: Some("true takes the management hold, false (or null) releases it"),
        ..node(
            "instances/outstanding/{id}/paused",
            None,
            "The management hold: true, false, or \"pending\" (requested from inside the \
             instance, taken when the caller's turn returns)",
        )
    },
    node(
        "instances/outstanding/{id}/endpoints",
        OBSERVATION,
        "Paths whose reads have effects, as strings: {store}",
    ),
    node(
        "instances/outstanding/{id}/blocks",
        OBSERVATION,
        "The instance's Blocks, by transcript key as one component",
    ),
    node(
        "instances/outstanding/{id}/blocks/{name}",
        OBSERVATION,
        "One Block: {turn, step}",
    ),
    Template {
        writable: true,
        accepts: Some("{\"resume\": true} (or null): release the Block's stop hold"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/turn",
            None,
            "The Block's turns: {status, held, unit, stamp?, turns, wake?, step?}; status is \
             created, running, idle, stopped or finished; held while the instance holds any \
             hold; step is \"pending\" or {failed} for a step requested from inside the \
             instance; a run-driven Block reads run_driven: true in place of unit",
        )
    },
    Template {
        writable: true,
        accepts: Some(STEP_ACCEPTS),
        returns: Some("instances/outstanding/{id}/blocks/{name}/turn"),
        ..node(
            "instances/outstanding/{id}/blocks/{name}/step",
            None,
            "Hold the instance, run one ordinary turn of the Block (reason step) once the hold \
             is established, and release; answers when the turn returns",
        )
    },
    node(
        "meta",
        OBSERVATION,
        "Path descriptors: {readable, writable, blocking, consuming, class?, template, \
         description, accepts?, returns?}",
    ),
];

impl Template {
    fn descriptor(&self) -> Value {
        let mut map = BTreeMap::from([
            ("readable".to_string(), Value::Bool(self.readable)),
            ("writable".to_string(), Value::Bool(self.writable)),
            ("blocking".to_string(), Value::Bool(self.blocking)),
            ("consuming".to_string(), Value::Bool(false)),
            ("template".to_string(), Value::from(self.path)),
            ("description".to_string(), Value::from(self.description)),
        ]);
        if let Some(class) = self.class {
            map.insert("class".to_string(), Value::from(class));
        }
        if let Some(accepts) = self.accepts {
            map.insert("accepts".to_string(), Value::from(accepts));
        }
        if let Some(returns) = self.returns {
            map.insert("returns".to_string(), Value::from(returns));
        }
        Value::Map(map)
    }

    fn matches(&self, parts: &[&str]) -> bool {
        if self.path.is_empty() {
            return parts.is_empty();
        }
        let template: Vec<&str> = self.path.split('/').collect();
        template.len() == parts.len()
            && template.iter().zip(parts).all(|(t, p)| match *t {
                "{id}" => PathComponent::id_of(p).is_some(),
                "{name}" => PathComponent::key_of(p).is_some(),
                literal => literal == *p,
            })
    }
}

/// What a step path reads as: its descriptor.
fn step_schema() -> Value {
    TEMPLATES
        .iter()
        .find(|t| t.path.ends_with("/step"))
        .expect("the step template")
        .descriptor()
}

/// `meta`: every template's descriptor, by template (one component each);
/// `meta/<path>`: the descriptor of the template `path` matches, navigable.
fn read_meta(rest: &Path) -> Option<Value> {
    if rest.is_empty() {
        return Some(Value::Map(
            TEMPLATES
                .iter()
                .map(|t| (t.path.to_string(), t.descriptor()))
                .collect(),
        ));
    }
    let parts: Vec<&str> = rest.iter().collect();
    // The longest prefix that is a served path names the descriptor; what
    // follows navigates it.
    for k in (1..=parts.len()).rev() {
        if let Some(template) = TEMPLATES.iter().find(|t| t.matches(&parts[..k])) {
            return navigate(template.descriptor(), &parts[k..]);
        }
    }
    // A key of the `meta` listing itself: the template, one component.
    let key = PathComponent::key_of(parts[0])?;
    let template = TEMPLATES.iter().find(|t| t.path == key)?;
    navigate(template.descriptor(), &parts[1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_template_describes_itself_and_matches_its_paths() {
        let meta = read_meta(&path!("")).unwrap();
        let Value::Map(map) = &meta else {
            panic!("meta is a map")
        };
        assert_eq!(map.len(), TEMPLATES.len());
        let step = read_meta(&path!("instances/outstanding/3/blocks/c/step")).unwrap();
        assert_eq!(step, step_schema());
        assert_eq!(
            read_meta(&path!("instances/outstanding/3/paused/writable")),
            Some(Value::Bool(true))
        );
        // Not canonical: no handle.
        assert_eq!(
            read_meta(&path!("instances/outstanding/03/paused/writable")),
            None
        );
        // Each listed key reads back.
        for (key, descriptor) in map {
            let at = Path::from_components(vec![PathComponent::encode(key).to_string()]);
            assert_eq!(read_meta(&at).as_ref(), Some(descriptor), "{key}");
        }
    }

    #[test]
    fn payloads_are_shape_checked() {
        let budget =
            |n: Value| step_budget(&Value::Map(BTreeMap::from([("budget".to_string(), n)])));
        assert_eq!(budget(Value::Integer(5)).unwrap(), 5);
        for bad in [Value::Integer(0), Value::Integer(-1), Value::from("5")] {
            assert!(matches!(budget(bad), Err(Error::InvalidArgument { .. })));
        }
        assert!(step_budget(&Value::Null).is_err());
        assert!(resume_request(&Value::Null).is_ok());
        let resume =
            |v: Value| resume_request(&Value::Map(BTreeMap::from([("resume".to_string(), v)])));
        assert!(resume(Value::Bool(true)).is_ok());
        assert!(matches!(
            resume(Value::Bool(false)),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn references_are_rebased_onto_the_instances_mount() {
        let mut value = Value::Map(BTreeMap::from([(
            "items".to_string(),
            Value::Array(vec![Reference::new("outstanding/0").to_value()]),
        )]));
        rebase(&mut value);
        assert_eq!(
            value.get(&path!("items/0/path")),
            Some(&Value::from("instances/outstanding/0"))
        );
        assert!(working(&path!("outstanding/0/store/x")));
        assert!(!working(&path!("outstanding/0/blocks")));
    }
}
