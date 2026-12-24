use super::*;
impl State {
    pub(super) fn reconcile(&mut self) -> Result<()> {
        if self.busy || self.revision == 0 || !self.mounting {
            return Ok(());
        }
        // A node announces services when the other side has opted into this
        // family. A leaf uses explicit hosts.provide/withdraw operations.
        let current: BTreeMap<_, _> = self
            .catalog
            .services
            .iter()
            .filter(|o| o.key.name.is_none())
            .map(|o| (o.key.service.clone(), o.clone()))
            .collect();
        if self.as_node && !self.enabled.contains("services") && !current.is_empty() {
            return Ok(());
        }
        let wanted = match self.draft.as_ref() {
            Some(d) if !d.reverting => d.rows.clone(),
            _ => self.requested.clone(),
        };
        // Rows hold leases for their injected services. Release rows ahead
        // of a withdrawal or replacement. If the same contract reappears
        // the row is remounted with the new generation.
        for (alias, (row, _)) in &self.rows {
            let schema = self.schemas.get(alias).ok_or("missing local schema")?;
            let suspended = !self.as_node
                && strings(&schema["inject"])?.iter().any(|dep| {
                    !current.contains_key(dep) || self.published.get(dep) != current.get(dep)
                });
            if !wanted.contains_key(alias) || suspended {
                return self.control("rows.unload", json!([row]), Command::Remove(alias.clone()));
            }
        }
        for (k, previous) in &self.published {
            if current.get(k) != Some(previous) {
                let (method, args) = if self.as_node {
                    (
                        "services.withdraw",
                        json!([{"name":k,"version":previous.lease*2+1}]),
                    )
                } else {
                    ("hosts.withdraw", json!([k]))
                };
                return self.control(method, args, Command::Withdraw(k.clone(), previous.lease));
            }
        }
        for (name, offer) in current {
            if !self.published.contains_key(&name) {
                return self.announce(offer);
            }
        }
        if !wanted.is_empty() && self.as_node && !self.enabled.contains("rows") {
            if self.link_epoch == 0 {
                return Ok(());
            }
            return self.refused();
        }
        let mut waiting = Vec::new();
        for (alias, config) in &wanted {
            // A peer can report a late activation failure after accepting
            // a row. Retry at most once per selection, never spin forever.
            if self.failures.get(alias).is_some_and(|n| *n >= 2) {
                waiting.push(alias.clone());
                continue;
            }
            let Some(entry) = self.aliases.get(alias) else {
                return self.refused();
            };
            let Some(schema) = self.schemas.get(alias) else {
                return self.control(
                    "rows.schema",
                    json!([entry]),
                    Command::Schema(alias.clone()),
                );
            };
            let inject = strings(&schema["inject"])?;
            if !self.as_node && inject.iter().any(|dep| !self.published.contains_key(dep)) {
                waiting.push(alias.clone());
                continue;
            }
            if let Some((row, old)) = self.rows.get(alias) {
                if config == old {
                    continue;
                }
                return self.control(
                    "rows.update",
                    json!([row, config]),
                    Command::Change(alias.clone(), config.clone()),
                );
            }
            self.next_row += 1;
            let key = format!("{alias}-{}", self.next_row);
            let args =
                json!([key,entry,config,[],inject,schema["provides"],{"scope":[],"id":alias}]);
            return self.control(
                "rows.load",
                args,
                Command::Activate(alias.clone(), config.clone(), key),
            );
        }
        if let Some(d) = self.draft.take() {
            if !d.reverting {
                self.requested = d.rows;
                self.confirmed = d.serial;
            }
            self.native.push_back(Frame::control(
                Tag::Ack,
                d.serial,
                &Ack {
                    accepted: !d.reverting,
                    waiting: if d.reverting { vec![] } else { waiting.clone() },
                },
            )?);
        } else if self.confirmed > 0 && waiting != self.waiting {
            self.native.push_back(Frame::control(
                Tag::Ack,
                self.confirmed,
                &Ack {
                    accepted: true,
                    waiting: waiting.clone(),
                },
            )?);
        }
        self.waiting = waiting;
        Ok(())
    }
    fn refused(&mut self) -> Result<()> {
        let Some(d) = self.draft.as_mut() else {
            return Err("external reconciliation failed".into());
        };
        if d.reverting {
            return Err("external rollback failed".into());
        }
        d.reverting = true;
        self.reconcile()
    }
    pub(super) fn complete(&mut self, command: Command, reply: Result<Value>) -> Result<()> {
        match command {
            Command::Offers | Command::Mount => {
                reply?;
                self.mounting = true;
            }
            Command::Publish(k, o) => {
                reply?;
                self.published.insert(k, o);
            }
            Command::Withdraw(k, lease) => {
                reply?;
                if self.published.get(&k).is_some_and(|old| old.lease == lease) {
                    self.published.remove(&k);
                }
            }
            Command::Schema(k) => {
                let Ok(schema) = reply else {
                    return self.refused();
                };
                if !schema.is_object() || strings(&schema["inject"]).is_err() {
                    return self.refused();
                }
                self.schemas.insert(k, schema);
            }
            Command::Activate(k, cfg, key) => {
                if reply.is_err() {
                    return self.refused();
                }
                self.rows.insert(k, (key, cfg));
            }
            Command::Change(k, cfg) => {
                if reply.is_err() {
                    // A foreign runtime may dispose the old row before
                    // reporting failure. Rebuild the last confirmed plan
                    // with a fresh id rather than claiming it is still live.
                    let d = self.draft.as_mut().ok_or("failed automatic update")?;
                    if d.reverting {
                        return Err("rollback refused".into());
                    }
                    d.reverting = true;
                    let Some((key, _)) = self.rows.get(&k) else {
                        return self.reconcile();
                    };
                    return self.control("rows.unload", json!([key]), Command::Remove(k));
                }
                let Some((_, active)) = self.rows.get_mut(&k) else {
                    return self.refused();
                };
                *active = cfg;
            }
            Command::Remove(k) => {
                reply?;
                self.rows.remove(&k);
            }
            _ => return Err("unexpected control outcome".into()),
        }
        Ok(())
    }
    // External nodes may ask for a *local allowlisted alias*. Never pass an
    // entry, file path or scope from the remote side to a loader.
    pub(super) fn local_change(
        &mut self,
        id: &str,
        method: &str,
        a: Vec<Value>,
    ) -> Result<Option<Value>> {
        let key = text(a.first().ok_or("missing key")?)?;
        let permit = |alias: &str| self.catalog.plugins.iter().any(|p| p == alias);
        if method == "rows.schema" {
            if !permit(key) {
                return Err("unknown alias".into());
            }
            return Ok(Some(data(
                json!({"config":null,"inject":[],"provides":{},"version":null,"announces":true}),
            )));
        }
        if self.edit.is_some() || self.local_serial == 0 {
            return Err("deployment pending".into());
        }
        let mut rows = self.local.clone();
        match method {
            "rows.load" => {
                if a.len() != 7
                    || rows.contains_key(key)
                    || a[3] != json!([])
                    || a[6]["scope"] != json!([])
                {
                    return Err("unsupported row or scope".into());
                }
                let alias = text(&a[1])?;
                if !permit(alias) || rows.values().any(|(name, _)| name == alias) {
                    return Err("unavailable row".into());
                }
                rows.insert(key.into(), (alias.to_string(), a[2].clone()));
            }
            "rows.update" if a.len() == 2 => {
                rows.get_mut(key).ok_or("unknown row")?.1 = a[1].clone()
            }
            "rows.unload" => {
                rows.remove(key);
            }
            _ => return Err("bad row operation".into()),
        }
        let selection = rows
            .values()
            .map(|(alias, config)| (alias, config))
            .collect::<BTreeMap<_, _>>();
        self.local_serial += 1;
        self.native
            .push_back(Frame::control(Tag::Desired, self.local_serial, &selection)?);
        self.edit = Some(LocalEdit {
            id: id.into(),
            rows,
        });
        Ok(None)
    }
    pub(super) fn receipt(&mut self, n: u64, ack: Ack) -> Result<()> {
        if n < self.local_serial {
            return Ok(());
        }
        if n != self.local_serial {
            return Err("unexpected edit receipt".into());
        }
        if let Some(edit) = self.edit.take() {
            if ack.accepted {
                self.local = edit.rows;
                self.success(&edit.id, undefined());
            } else {
                self.refuse(&edit.id, "local configuration rejected");
            }
        } else if !ack.accepted {
            return Err("invalid local receipt".into());
        }
        Ok(())
    }
}
