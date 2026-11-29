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
//!   `input` (or no class at all) is recorded whole.
//!
//! A wired mount's descriptors are read through the block's own namespace,
//! at `<mount>/meta/<rest>`, so a lookup crosses exactly the routing a
//! direct read would. The `/iso` surface describes itself (its `meta` table
//! and the spec 12 class defaults).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use structfs_core_store::{path, Path, PathComponent, Value};

use crate::namespace::WiringTable;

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
}

/// What the runtime reads from one descriptor. Fields a descriptor leaves
/// out (or spells with the wrong type) are undeclared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Descriptor {
    pub(crate) blocking: Option<bool>,
    pub(crate) consuming: Option<bool>,
    pub(crate) class: Option<Class>,
}

impl Descriptor {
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
fn placeholder(component: &str) -> bool {
    component.len() > 2 && component.starts_with('{') && component.ends_with('}')
}

/// Whether `template` (`tcp/conns/{id}/rx/{max}`) matches `rest`, each
/// placeholder matching any one component.
pub(crate) fn template_matches(template: &str, rest: &[&str]) -> bool {
    let parts: Vec<&str> = template.split('/').collect();
    parts.len() == rest.len()
        && parts
            .iter()
            .zip(rest)
            .all(|(t, c)| placeholder(t) || t == c)
}

/// A path with its canonical decimal components (ids, sizes) blanked: the
/// key a mount's descriptors are cached under.
type Shape = Vec<Option<String>>;

fn shape(rest: &Path) -> Shape {
    rest.iter()
        .map(|c| PathComponent::id_of(c).is_none().then(|| c.to_string()))
        .collect()
}

/// Whether a descriptor naming `template` may be cached for every path of
/// `rest`'s shape: the template has a placeholder wherever `rest` has a
/// canonical decimal, and the same literal (or a placeholder) elsewhere.
/// A store that names a descriptor's template promises that every path the
/// template matches shares the descriptor, so paths differing only in
/// their ids do.
fn covers(template: &str, rest: &Path) -> bool {
    let parts: Vec<&str> = template.split('/').collect();
    parts.len() == rest.len()
        && parts.iter().zip(rest.iter()).all(|(t, c)| {
            if PathComponent::id_of(c).is_some() {
                placeholder(t)
            } else {
                placeholder(t) || *t == c
            }
        })
}

/// The most shapes one mount caches; past it, lookups read the lens.
const MAX_SHAPES: usize = 256;

/// What the runtime has learned about one mount's meta lens.
#[derive(Default)]
struct MountMeta {
    /// Whether `<mount>/meta` reads as a map (probed once, on first use).
    serves: Option<bool>,
    shapes: HashMap<Shape, Descriptor>,
}

/// A block namespace's view of its mounts' meta lenses, and the routing
/// they (and watches) are read through.
pub(crate) struct MetaLens {
    client: structfs_service::Client,
    context: structfs_service::CallContext,
    wiring: Arc<WiringTable>,
    mounts: Mutex<HashMap<Path, MountMeta>>,
}

impl MetaLens {
    pub(crate) fn new(
        client: structfs_service::Client,
        context: structfs_service::CallContext,
        wiring: Arc<WiringTable>,
    ) -> Self {
        Self {
            client,
            context,
            wiring,
            mounts: Mutex::default(),
        }
    }

    /// The namespace's routing, under the block's call context.
    pub(crate) fn client(&self) -> structfs_service::Client {
        self.client.with_context(self.context.clone())
    }

    pub(crate) fn wiring(&self) -> &WiringTable {
        &self.wiring
    }

    fn mounts(&self) -> std::sync::MutexGuard<'_, HashMap<Path, MountMeta>> {
        self.mounts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The descriptor `at` (a namespace path beneath a wired mount)
    /// declares, read at `<mount>/meta/<rest>`. `None` when nothing is
    /// wired there, the mount serves no meta lens (`<mount>/meta` does not
    /// read as a map — probed once per mount), or the lens describes
    /// nothing at `at`. A descriptor naming its `template` is cached for
    /// the paths the template covers ([`covers`]); others are read each
    /// time.
    pub(crate) async fn describe(&self, at: &Path) -> Option<Descriptor> {
        let (_, rest, prefix) = self.wiring.resolve(at)?;
        let prefix = prefix.clone();
        let key = shape(&rest);
        let serves = match self.mounts().get(&prefix) {
            Some(mount) => match mount.serves {
                Some(false) => return None,
                serves => {
                    if let Some(found) = mount.shapes.get(&key) {
                        return Some(found.clone());
                    }
                    serves
                }
            },
            None => None,
        };
        let lens = prefix.join(&path!("meta"));
        if serves.is_none() {
            // A failed probe (a refused or unmounted store) is not
            // remembered: the mount may answer later.
            let found = self.client().read(&lens).await.ok()?;
            let serves = matches!(
                found.and_then(|r| r.as_value().cloned()),
                Some(Value::Map(_))
            );
            self.mounts().entry(prefix.clone()).or_default().serves = Some(serves);
            if !serves {
                return None;
            }
        }
        let found = self.client().read(&lens.join(&rest)).await.ok()??;
        let (descriptor, template) = Descriptor::from_value(found.as_value()?)?;
        if template.is_some_and(|template| covers(&template, &rest)) {
            let mut mounts = self.mounts();
            let mount = mounts.entry(prefix).or_default();
            if mount.shapes.len() < MAX_SHAPES {
                mount.shapes.insert(key, descriptor.clone());
            }
        }
        Some(descriptor)
    }
}

/// The spec 12 class of an operation on `rel` beneath `/iso`, where it is
/// not `input`: the writes that leave the block (`effect`). The surface
/// declares no `observation` path.
pub(crate) fn iso_class(rel: &Path) -> Option<Class> {
    let parts: Vec<&str> = rel.iter().collect();
    match parts.as_slice() {
        ["stdio", "stdout" | "stderr"]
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
    fn templates_cover_only_their_id_shapes() {
        let at = |text: &str| Path::parse(text).unwrap();
        assert!(covers(
            "tcp/conns/{id}/rx/{max}",
            &at("tcp/conns/3/rx/1024")
        ));
        assert!(covers("resolve/{name}/ready", &at("resolve/web/ready")));
        // A literal where the path has an id would cache other ids wrongly.
        assert!(!covers("tcp/conns/0/ready", &at("tcp/conns/0/ready")));
        assert!(!covers("tcp/conns/{id}", &at("tcp/conns/3/rx")));
        assert!(!covers("udp/{id}", &at("tcp/3")));
        // Non-canonical decimals are literals, not ids.
        assert_eq!(
            shape(&at("a/01/2")),
            vec![Some("a".into()), Some("01".into()), None]
        );

        assert!(template_matches("time/after/{ms}", &["time", "after", "5"]));
        assert!(!template_matches("time/after/{ms}", &["time", "after"]));
        assert!(!template_matches("time/{}", &["time", "x"]));
    }

    #[test]
    fn iso_effects_are_the_writes_that_leave_the_block() {
        for effect in [
            "stdio/stdout",
            "stdio/stderr",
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
        for input in ["time/now", "server/requests", "watches", "stdio/stdin"] {
            assert_eq!(iso_class(&Path::parse(input).unwrap()), None, "{input}");
        }
    }
}
