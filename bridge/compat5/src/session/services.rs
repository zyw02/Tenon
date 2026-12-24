use super::*;
impl State {
    pub(super) fn release(&mut self, n: u64) {
        self.output(json!({"op":"release","reference":n,"count":1}));
    }
    fn drop_binding(&mut self, route: Binding) -> Result<()> {
        match route {
            Binding::Target(name) => self.control("release", json!([name]), Command::Release)?,
            Binding::Functions(map) => {
                for n in map.into_values() {
                    self.release(n);
                }
            }
            Binding::Object(n) => self.release(n),
        }
        Ok(())
    }
    pub(super) fn publish(&mut self) -> Result<()> {
        if self.host.is_some() {
            self.sequence += 1;
            let listing = Catalog {
                services: self.remote.values().map(|s| s.offer.clone()).collect(),
                plugins: self.aliases.keys().cloned().collect(),
                ..Catalog::default()
            };
            self.native
                .push_back(Frame::control(Tag::Catalog, self.sequence, &listing)?);
        }
        Ok(())
    }
    fn note(
        &mut self,
        name: &str,
        revision: u64,
        methods: Option<Methods>,
        target: Option<Binding>,
    ) -> Result<()> {
        let old = self.versions.get(name).copied().unwrap_or(0);
        let Some(mut shape) = self.contracts.get(name).cloned() else {
            if let Some(b) = target {
                self.drop_binding(b)?;
            }
            return Ok(());
        };
        if revision <= old {
            if let Some(b) = target {
                self.drop_binding(b)?;
            }
            return Ok(());
        }
        if methods.as_ref().is_some_and(|m| {
            shape
                .methods
                .keys()
                .any(|k| !matches!(m.get(k).map(String::as_str), Some("async" | "sync")))
        }) {
            if let Some(b) = target {
                self.drop_binding(b)?;
            }
            // A newer, incompatible publication invalidates the old
            // generation. It does not entitle us to keep invoking it.
            self.versions.insert(name.into(), revision);
            if let Some(previous) = self.remote.remove(name) {
                self.drop_binding(previous.binding)?;
                self.publish()?;
            }
            return Ok(());
        }
        if let Some(previous) = self.remote.remove(name) {
            self.drop_binding(previous.binding)?;
        }
        self.versions.insert(name.into(), revision);
        if let Some(binding) = target {
            self.serial += 1;
            shape.lease = self.serial;
            shape.path = vec![self.peer.clone()];
            self.remote.insert(
                name.into(),
                Imported {
                    offer: shape,
                    binding,
                },
            );
        }
        self.publish()
    }
    pub(super) fn advertisement(&mut self, method: &str, input: &Value) -> Result<()> {
        if method == "services.announce" && self.as_node {
            let record = &input["value"][0];
            if input["type"] != "list" || record["type"] != "record" {
                return Err("expected service record".into());
            }
            let fields = &record["value"];
            let name = decode(&fields["name"])?;
            let revision = decode(&fields["version"])?
                .as_u64()
                .ok_or("missing version")?;
            let methods = serde_json::from_value::<Methods>(decode(&fields["shape"])?)?;
            let service = &fields["service"];
            let binding = if service["type"] == "record" {
                let functions = service["value"].as_object().ok_or("expected methods")?;
                let mut refs = BTreeMap::new();
                for (m, v) in functions {
                    refs.insert(m.clone(), reference(v, "function")?);
                }
                if methods.keys().any(|m| !refs.contains_key(m)) {
                    return Err("incomplete function record".into());
                }
                Binding::Functions(refs)
            } else {
                Binding::Object(reference(service, "object")?)
            };
            return self.note(text(&name)?, revision, Some(methods), Some(binding));
        }
        let params = decode(input)?;
        if method == "services.withdraw" && self.as_node {
            let s = &params[0];
            return self.note(
                text(&s["name"])?,
                s["version"].as_u64().ok_or("missing revision")?,
                None,
                None,
            );
        }
        if method != "service" || self.as_node {
            return Err("wrong announcement family".into());
        }
        let revision = params[2].as_u64().ok_or("missing service revision")?;
        let name = text(&params[0])?;
        if params[1].is_null() {
            return self.note(name, revision, None, None);
        }
        let meta = &params[3];
        let methods = if meta.is_null() {
            self.schemas
                .values()
                .find_map(|s| serde_json::from_value::<Methods>(s["provides"][name].clone()).ok())
        } else {
            Some(serde_json::from_value(meta["methods"].clone())?)
        };
        self.note(
            name,
            revision,
            methods,
            Some(Binding::Target(text(&params[1])?.into())),
        )
    }
    pub(super) fn announce(&mut self, offer: Offer) -> Result<()> {
        let name = offer.key.service.clone();
        let mut methods = Methods::new();
        for m in offer.methods.keys() {
            methods.insert(m.clone(), "async".into());
        }
        if !self.as_node {
            return self.control(
                "hosts.provide",
                json!([name, methods]),
                Command::Publish(name, offer),
            );
        }
        if self.exported.len() + offer.methods.len() > self.limit * 8 {
            return Err("too many exported references".into());
        }
        let mut functions = serde_json::Map::new();
        for m in offer.methods.keys() {
            self.refs += 1;
            self.exported
                .insert(self.refs, (name.clone(), m.clone(), offer.lease));
            functions.insert(m.clone(), grant(self.refs));
        }
        let fields = json!({
            "name":data(json!(name)),"plugin":data(json!(format!("aios-{}",offer.lease))),
            "shape":data(json!(methods)),"version":data(json!(offer.lease*2)),
            "service":{"type":"record","value":functions},
        });
        self.request(
            json!({"op":"invoke","target":"","method":"services.announce","path":[],
            "args":{"type":"list","value":[{"type":"record","value":fields}]}}),
            Command::Publish(name, offer),
            None,
        )
    }
    pub(super) fn answer(&mut self, t: &Ticket, value: Result<Value>, started: bool) -> Result<()> {
        let outcome = match value {
            Ok(payload) => Outcome::Ok {
                request_id: t.id.clone(),
                payload,
            },
            Err(_) => Outcome::Error {
                request_id: t.id.clone(),
                error: Failure {
                    code: if started { "remote_failure" } else { "revoked" }.into(),
                    message: if started {
                        "external call failed"
                    } else {
                        "binding unavailable"
                    }
                    .into(),
                    stage: if started {
                        Stage::Execution
                    } else {
                        Stage::Admission
                    },
                    started: if started { None } else { Some(false) },
                },
            },
        };
        let env = self.envelope(t.version.clone(), Body::Response(outcome));
        self.native
            .push_back(Frame::new(Tag::Response, t.number, t.lease, env.encode()?));
        Ok(())
    }
    fn envelope(&self, version: String, body: Body) -> Envelope {
        Envelope {
            protocol_version: PROTOCOL_VERSION.into(),
            source: self.peer.clone(),
            scope_id: self.scope.clone(),
            revision: 1,
            version,
            body,
        }
    }
    fn verified(&self, f: &Frame) -> Result<Envelope> {
        let m = Envelope::decode(&f.data)?;
        let host = self.host.as_ref().ok_or("missing hello")?;
        if m.source != host.sender || m.scope_id != host.scope || m.revision != host.epoch {
            return Err("invalid AIOS sender".into());
        }
        Ok(m)
    }
    pub(super) fn invoke(&mut self, f: Frame) -> Result<()> {
        let env = self.verified(&f)?;
        let (major, minor) = env.contract_version()?;
        let Body::Request {
            key,
            name,
            method,
            request_id,
            parent_request_id,
            payload,
            ..
        } = env.body
        else {
            return Err("missing request".into());
        };
        let t = Ticket {
            id: request_id,
            number: f.serial,
            lease: f.lease,
            version: env.version,
        };
        let Some(s) = self.remote.get(&key).filter(|s| {
            s.offer.key.name == name
                && s.offer.lease == t.lease
                && s.offer.key.major == major
                && s.offer.minor >= minor
                && s.offer.methods.contains_key(&method)
        }) else {
            return self.answer(&t, Err("revoked".into()), false);
        };
        let path = if let Some(p) = parent_request_id {
            let Some(entry) = self.callbacks.get(&p) else {
                return self.answer(&t, Err("stale parent".into()), false);
            };
            entry.path.clone()
        } else {
            vec![]
        };
        let args = data(argument(payload, s.offer.methods[&method])?);
        let req = match &s.binding {
            Binding::Target(handle) => {
                json!({"op":"invoke","path":path,"target":handle,"method":method,"args":args})
            }
            Binding::Functions(refs) => {
                json!({"op":"call","path":path,"reference":refs.get(&method).ok_or("method withdrawn")?,"args":args})
            }
            Binding::Object(n) => {
                json!({"op":"call","path":path,"reference":n,"method":method,"args":args})
            }
        };
        self.request(req, Command::Call(t), None)
    }
    pub(super) fn callback(&mut self, id: &str, item: &Value) -> Result<()> {
        if self.callbacks.len() >= self.limit {
            return Err("overloaded".into());
        }
        let (name, method, lease) = if item["op"] == "call" {
            let n = item["reference"].as_u64().ok_or("missing reference")?;
            let (s, m, lease) = self.exported.get(&n).ok_or("revoked")?;
            (s.as_str(), m.as_str(), Some(*lease))
        } else {
            let prefix = if self.as_node { "row:" } else { "host:" };
            (
                text(&item["target"])?
                    .strip_prefix(prefix)
                    .ok_or("invalid target")?,
                text(&item["method"])?,
                None,
            )
        };
        let service = self
            .catalog
            .services
            .iter()
            .find(|s| {
                s.key.name.is_none() && s.key.service == name && lease.is_none_or(|n| n == s.lease)
            })
            .ok_or("unknown service")?;
        let arity = *service.methods.get(method).ok_or("unknown method")?;
        let body = payload(decode(&item["args"])?, arity)?;
        let mut path = serde_json::from_value::<Vec<String>>(item["path"].clone())?;
        if path.len() > 64 || path.iter().any(|p| p == id || p.len() > 192) {
            return Err("invalid call chain".into());
        }
        let mut parent = None;
        for p in path.iter().rev() {
            if !p.starts_with(&format!("{}:", self.id)) {
                continue;
            }
            let pending = self
                .pending
                .get(p)
                .or_else(|| self.pending.values().find(|x| x.root == *p))
                .ok_or("stale parent")?;
            if let Command::Call(t) = &pending.task {
                parent = Some(t.id.clone());
            }
            break;
        }
        path.push(id.into());
        self.req += 1;
        let rid = format!("external:{}", self.req);
        let t = Ticket {
            id: id.into(),
            number: self.req,
            lease: service.lease,
            version: format!("{}.{}", service.key.major, service.minor),
        };
        let env = self.envelope(
            t.version.clone(),
            Body::Request {
                request_id: rid.clone(),
                parent_request_id: parent,
                key: name.into(),
                name: None,
                method: method.into(),
                payload: body,
                deadline: None,
            },
        );
        self.native
            .push_back(Frame::new(Tag::Request, t.number, t.lease, env.encode()?));
        self.callbacks.insert(
            rid,
            Invocation {
                ticket: t,
                path,
                cancelled: false,
            },
        );
        Ok(())
    }
    pub(super) fn result(&mut self, f: Frame) -> Result<()> {
        let m = self.verified(&f)?;
        let Body::Response(outcome) = m.body else {
            return Err("missing reply".into());
        };
        let id = match &outcome {
            Outcome::Ok { request_id, .. } | Outcome::Error { request_id, .. } => request_id,
        };
        let call = self.callbacks.remove(id).ok_or("invalid callback id")?;
        let t = call.ticket;
        if f.serial != t.number || f.lease != t.lease || m.version != t.version {
            return Err("stale callback".into());
        }
        if !call.cancelled {
            match outcome {
                Outcome::Ok { payload, .. } => self.success(&t.id, data(payload)),
                Outcome::Error { .. } => {
                    self.refuse(&t.id, "AIOS service rejected or failed the call")
                }
            }
        }
        Ok(())
    }
    pub(super) fn cancel(&mut self, f: Frame) -> Result<()> {
        let msg = self.verified(&f)?;
        let Body::Cancel { request_id } = msg.body else {
            return Err("invalid cancellation".into());
        };
        if let Some(id) = self.awaited.remove(&request_id) {
            let p = self.pending.remove(&id).ok_or("unknown call")?;
            let Command::Call(t) = p.task else {
                return Err("incorrect cancellation".into());
            };
            if f.serial != t.number || f.lease != t.lease || msg.version != t.version {
                return Err("stale cancellation".into());
            }
            if self.discarded.len() >= self.limit {
                return Err("too many unconfirmed cancellations".into());
            }
            self.output(json!({"op":"cancel","id":id}));
            self.discarded.insert(id);
            if let Some(n) = p.awaiting {
                self.release(n);
            }
            self.answer(&t, Err("cancelled".into()), true)?;
        }
        Ok(())
    }
    pub(super) fn stop(&mut self, id: &str) -> Result<()> {
        if let Some((rid, job)) = self
            .callbacks
            .iter_mut()
            .find(|(_, j)| j.ticket.id == id && !j.cancelled)
        {
            job.cancelled = true;
            let t = job.ticket.clone();
            let body = Body::Cancel {
                request_id: rid.clone(),
            };
            let cancel = self.envelope(t.version, body);
            self.native
                .push_back(Frame::new(Tag::Cancel, t.number, t.lease, cancel.encode()?));
            self.output(json!({"op":"ack","id":id}));
        }
        Ok(())
    }
}
