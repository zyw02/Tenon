//! Host-resident JSON adapters. Only approved topic names are interned; guest
//! types, functions, and payloads do not enter the contract catalog.
use super::{
    AsyncWaterfall, Bail, Descriptor, Direction, Emit, Event, EventShape, Parallel, Resolution,
    Result, Serial, TopicContract, TopicId, Value, Waterfall,
};
use kernel::Topic;
use plugin_sdk::channel::events::NamedEventCodec;
use std::{
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
    sync::{Arc, Mutex},
};

const MAX_TOPICS: usize = 1024;
static NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

#[derive(Default)]
pub(super) struct Catalog(Mutex<BTreeMap<String, Entry>>);

#[derive(Clone)]
struct Entry {
    descriptor: Arc<Descriptor>,
    phase: Phase,
}

// Senders declare only the message shape; they cannot define a Hook phase.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Unset,
    Unphased,
    Named(String),
}

struct Pending<'a> {
    shape: &'a EventShape,
    version: (u16, u16),
    phase: Phase,
}

impl Catalog {
    pub(super) fn wire_codec(&self, name: &str) -> Result<NamedEventCodec> {
        let entries = self.0.lock().expect("incremental events");
        let descriptor = &entries.get(name).ok_or("unregistered event")?.descriptor;
        let (_, minor) = validate(&descriptor.shape)?;
        Ok(codec_at(
            descriptor.topic.id(),
            minor,
            &descriptor.shape.mode,
        ))
    }

    pub(super) fn snapshot(&self) -> Self {
        Self(Mutex::new(
            self.0.lock().expect("incremental events").clone(),
        ))
    }

    pub(super) fn contains(&mut self, name: &str) -> bool {
        self.0
            .get_mut()
            .expect("incremental events")
            .contains_key(name)
    }

    pub(super) fn resolve<T>(
        &self,
        declarations: &[(&EventShape, Direction)],
        mode: Resolution,
        resolve_services: impl FnOnce() -> Result<T>,
    ) -> Result<(Vec<Arc<Descriptor>>, T)> {
        let allow_new = mode != Resolution::Replacement;
        let mut known = self.0.lock().expect("incremental events");
        let mut pending = BTreeMap::new();
        for &(shape, direction) in declarations {
            let version = validate(shape)?;
            let key = shape.topic.as_str();
            let old = known.get(key);
            if old.is_none() && !allow_new {
                return Err(format!("unapproved incremental event {key}").into());
            }
            let candidate = pending.entry(key).or_insert_with(|| Pending {
                shape,
                version,
                phase: old.map_or(Phase::Unset, |entry| entry.phase.clone()),
            });
            if !shape.compatible(candidate.shape)
                || old.is_some_and(|entry| !entry.descriptor.shape.compatible(shape))
            {
                return Err(format!("incompatible incremental event {key}").into());
            }
            if !matches!(direction, Direction::Emit) {
                let phase = shape.phase.clone().map_or(Phase::Unphased, Phase::Named);
                match &candidate.phase {
                    Phase::Unset if allow_new => candidate.phase = phase,
                    previous if *previous == phase => (),
                    _ => return Err(format!("incompatible hook phase for {key}").into()),
                }
            }
        }
        let mut names = NAMES.lock().expect("incremental event names");
        let needed = pending.keys().filter(|key| !names.contains(**key)).count();
        if names.len() + needed > MAX_TOPICS {
            return Err("incremental event contract capacity exhausted".into());
        }
        // No mutations before the other part of this declaration has passed.
        let services = resolve_services()?;
        if mode == Resolution::Preview {
            return Ok((Vec::new(), services));
        }
        if allow_new {
            for (key, candidate) in pending {
                let entry = known.entry(key.into()).or_insert_with(|| {
                    let name = names.get(key).copied().unwrap_or_else(|| {
                        let name = Box::leak(key.to_owned().into_boxed_str());
                        names.insert(name);
                        name
                    });
                    Entry {
                        descriptor: Arc::new(descriptor(name, &candidate)),
                        phase: Phase::Unset,
                    }
                });
                entry.phase = candidate.phase;
            }
        }
        Ok((
            declarations
                .iter()
                .map(|(shape, _)| known[&shape.topic].descriptor.clone())
                .collect(),
            services,
        ))
    }
}

fn identifier(value: &str, slash: bool) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b) || (slash && b == b'/'))
}

fn validate(shape: &EventShape) -> Result<(u16, u16)> {
    let version = shape
        .version
        .split_once('.')
        .and_then(|(major, minor)| major.parse::<u16>().ok().zip(minor.parse::<u16>().ok()));
    let Some((major, minor)) =
        version.filter(|(major, minor)| shape.version == format!("{major}.{minor}"))
    else {
        return Err(format!("invalid incremental event version for {}", shape.topic).into());
    };
    if !identifier(&shape.topic, true)
        || shape.topic.starts_with("aios.")
        || !matches!(
            shape.mode.as_str(),
            "emit" | "bail" | "serial" | "parallel" | "waterfall" | "waterfall_async"
        )
        || shape.signature.trim().is_empty()
        || shape.signature.len() > 4096
        || shape
            .phase
            .as_deref()
            .is_some_and(|phase| !identifier(phase, true))
    {
        return Err(format!("invalid incremental event contract {}", shape.topic).into());
    }
    Ok((major, minor))
}

// Charge the owned JSON tree to buffered event history, in addition to the
// inline Value. Strings, array storage, and object entries all contribute.
fn retained_bytes(value: &Value) -> usize {
    let child_bytes = match value {
        Value::String(text) => text.capacity(),
        Value::Array(children) => children.iter().fold(
            (children.capacity() - children.len()).saturating_mul(size_of::<Value>()),
            |sum, child| sum.saturating_add(retained_bytes(child)),
        ),
        Value::Object(children) => children.iter().fold(0usize, |sum, (key, child)| {
            sum.saturating_add(size_of::<String>())
                .saturating_add(key.capacity())
                .saturating_add(retained_bytes(child))
        }),
        _ => 0,
    };
    size_of::<Value>().saturating_add(child_bytes)
}

macro_rules! wire_modes {
    ($($mode:literal => $ty:ident : $adapter:ident),+ $(,)?) => {
        $(
            struct $ty;
            impl Topic for $ty {
                // Never used as a dispatch address. The catalog supplies it.
                const ID: TopicId = TopicId { name: "aios.native.event", major: 1 };
                const ASYNC_LISTENER: Option<bool> =
                    Some(<$adapter as plugin_sdk::events::Mode<Self>>::ASYNC);
                const COLLECT_LISTENER_ERRORS: bool = true;
                type Payload = Value;
                fn retained_bytes(value: &Value) -> usize { retained_bytes(value) }
            }
            impl Event for $ty {
                type Mode = $adapter;
                type Value = Value;
            }
        )+
        pub(super) fn listener_contract(mode: &str) -> TopicContract {
            match mode {
                $($mode => TopicContract::of::<$ty>(),)+
                _ => unreachable!("validated event mode"),
            }
        }
        fn codec_at(id: TopicId, minor: u16, mode: &str) -> NamedEventCodec {
            match mode {
                $($mode => NamedEventCodec::at::<$ty>(id, minor),)+
                _ => unreachable!("validated event mode"),
            }
        }
        fn descriptor(name: &'static str, candidate: &Pending<'_>) -> Descriptor {
            let (major, minor) = candidate.version;
            let id = TopicId { name, major };
            let mut shape = candidate.shape.clone();
            shape.phase = None;
            match shape.mode.as_str() {
                $($mode => Descriptor::new::<$ty>(shape, TopicContract::at::<$ty>(id, minor)),)+
                _ => unreachable!("validated event mode"),
            }
        }
    }
}
wire_modes! {
    "emit" => Notification: Emit,
    "bail" => Decision: Bail,
    "serial" => SerialDecision: Serial,
    "parallel" => ParallelNotification: Parallel,
    "waterfall" => InlineHook: Waterfall,
    "waterfall_async" => AsyncHook: AsyncWaterfall,
}
