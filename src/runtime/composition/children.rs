//! A child is an ordinary component in the same plan as its owner. Only the
//! owner can override the initial request. No second runtime or task is needed.
use super::*;
use crate::CallContext;
use crate::service::ServiceAccess;

#[derive(Clone, Eq, PartialEq)]
pub(super) struct ChildEdit {
    owner: crate::Context,
    child: String,
    mounted: bool,
}
pub(super) type ChildSelections = BTreeMap<String, ChildEdit>;
type Expanded<'a> = (Vec<&'a Choice>, BTreeMap<&'static str, &'static str>);

/// Compiled once per target. Indices refer to the stable, sorted choices.
/// Predecessors use the same verified representation as service dependencies.
#[derive(Debug)]
pub(super) struct ChildOrder {
    choices: Vec<usize>,
    predecessors: Vec<Vec<usize>>,
}

impl Target {
    /// Authorize one direct child, including the configuration and routes that
    /// it may use. The parent requests it via Manifest::mounts or CallContext.
    /// Unrequested grants reserve no instance, task, service or exclusive lease.
    pub fn allow_child(mut self, owner: &'static str, child: ComponentSelection<'_>) -> Self {
        self.choices.push(Choice {
            id: child.id.to_owned(),
            owner: Some(owner),
            configuration: child.configuration,
            routes: child.routes,
        });
        self
    }

    fn choice(&self, id: &str) -> Option<&Choice> {
        let i = self
            .choices
            .binary_search_by(|c| c.id.as_str().cmp(id))
            .ok()?;
        Some(&self.choices[i])
    }

    pub(super) fn child_owner(&self, child: &str) -> Option<&'static str> {
        self.choice(child)?.owner
    }

    // Drop requests from instances which cannot possibly survive a host
    // change before testing for address conflicts. Follow the old plan in
    // dependency order, since losing any predecessor forces a restart too.
    fn carried_requests(&self, prior: &Generation) -> ChildSelections {
        let Some(old) = &prior.managed else {
            return ChildSelections::new();
        };
        if old.children.is_empty() || std::ptr::eq(self, old.target.as_ref()) {
            return old.children.clone();
        }
        let mut possible = BTreeSet::new();
        for &id in prior.plan.startup_order() {
            if self
                .choice(id)
                .zip(old.target.choice(id))
                .is_some_and(|(a, b)| a.same_slot(b))
                && prior
                    .plan
                    .dependencies(id)
                    .expect("active component")
                    .keys()
                    .all(|p| possible.contains(p))
            {
                possible.insert(id);
            }
        }
        old.children
            .iter()
            .filter(|(id, e)| {
                let owner = e.owner.component();
                self.child_owner(id) == Some(owner) && possible.contains(owner)
            })
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect()
    }

    pub(super) fn compile_children(&self) -> Result<Option<Arc<ChildOrder>>, PrepareError> {
        if self.choices.iter().all(|c| c.owner.is_none()) {
            return Ok(None);
        }
        let mut choices = Vec::with_capacity(self.choices.len());
        let mut edges = BTreeMap::<_, Vec<_>>::new();
        for (i, choice) in self.choices.iter().enumerate() {
            match choice.owner {
                Some(owner) => edges.entry(owner).or_default().push(i),
                None => choices.push(i),
            }
        }
        let mut predecessors = vec![Vec::new(); choices.len()];
        let mut parent = 0;
        while parent < choices.len() {
            let id = &self.choices[choices[parent]].id;
            for index in edges.remove(id.as_str()).unwrap_or_default() {
                choices.push(index);
                predecessors.push(vec![parent]);
            }
            parent += 1;
        }
        if let Some((&owner, _)) = edges.first_key_value() {
            return Err(PrepareError::InvalidTarget(format!(
                "owner {owner} has no root or belongs to an ownership cycle"
            )));
        }
        Ok(Some(Arc::new(ChildOrder {
            choices,
            predecessors,
        })))
    }

    pub(super) fn expand_children<'a>(
        &'a self,
        catalog: &Catalog,
        idle: &BTreeSet<&str>,
        overrides: &ChildSelections,
        report: &mut TargetReport,
    ) -> Result<Expanded<'a>, PrepareError> {
        let mut selected = Vec::with_capacity(self.choices.len());
        let mut owners = BTreeMap::new();
        let requested = if let Some(tree) = &self.child_order {
            let inputs: Vec<_> = tree
                .choices
                .iter()
                .map(|&i| {
                    let choice = &self.choices[i];
                    if let Some(owner) = choice.owner {
                        let parent = catalog.manifest(owner);
                        crate::rules::wants_child(
                            parent.is_some(),
                            parent.is_some_and(|p| p.mounts.contains(choice.id.as_str())),
                            overrides.get(&choice.id).map(|e| e.mounted),
                        )
                    } else {
                        !idle.contains(choice.id.as_str())
                    }
                })
                .collect();
            Some(
                crate::rules::runnable(&inputs, &tree.predecessors)
                    .ok_or_else(|| PrepareError::InvalidTarget("invalid child order".into()))?,
            )
        } else {
            None
        };
        for i in 0..self.choices.len() {
            let index = self.child_order.as_ref().map_or(i, |tree| tree.choices[i]);
            let choice = &self.choices[index];
            if !requested
                .as_ref()
                .map_or_else(|| !idle.contains(choice.id.as_str()), |mask| mask[i])
            {
                continue;
            }
            if let Some(parent) = choice.owner {
                report.requested_children.insert(choice.id.clone(), parent);
            }
            let Some(registered) = catalog.manifest(&choice.id) else {
                if choice.owner.is_some() {
                    report.unregistered.push(choice.id.clone());
                }
                continue;
            };
            for &child in &registered.mounts {
                if self.child_owner(child) != Some(registered.id) {
                    return Err(PrepareError::InvalidTarget(format!(
                        "{} has no grant for child {child}",
                        registered.id
                    )));
                }
            }
            if let Some(owner) = choice.owner {
                owners.insert(registered.id, owner);
            }
            selected.push(choice);
        }
        report.unregistered.sort();
        Ok((selected, owners))
    }

    pub(super) fn resolve_children(
        self: &Arc<Self>,
        state: &State,
        name: &str,
        components: &ComponentBatch,
        failures: &BTreeMap<&'static str, String>,
        edit: Option<&ChildEdit>,
    ) -> Result<ResolvedSelection, PrepareError> {
        let scope = state.scopes.get(name);
        let prior = scope.and_then(|s| s.active.as_ref());
        let mut overrides = prior.map(|g| self.carried_requests(g)).unwrap_or_default();
        let edit = edit.filter(|e| {
            !prior
                .and_then(|g| g.managed.as_ref())
                .is_some_and(|m| m.report.requested_children.contains_key(&e.child) == e.mounted)
        });
        if let Some(edit) = edit {
            overrides.insert(edit.child.clone(), edit.clone());
        }
        // The plan itself decides which owners survive. Forget requests of a
        // replaced owner before any factory is called. Each retry drops at
        // least one edit, even when a whole subtree is being replaced.
        loop {
            let selection = self.resolve(state, name, components, failures, &overrides)?;
            if overrides.is_empty() {
                return Ok(selection);
            }
            let retained: BTreeSet<_> = scope
                .into_iter()
                .flat_map(|s| s.changes(&selection))
                .filter_map(|change| match change {
                    ComponentChange::Retain(id) => Some(id),
                    _ => None,
                })
                .collect();
            let previous = overrides.len();
            overrides.retain(|id, e| {
                let owner = e.owner.component();
                let same = prior
                    .and_then(|g| g.owners.get(owner))
                    .is_some_and(|o| o.context.same_instance(&e.owner));
                crate::rules::keep_child_request(
                    same,
                    self.child_owner(id) == Some(owner),
                    retained.contains(owner),
                )
            });
            if edit.is_some_and(|e| !overrides.contains_key(&e.child)) {
                return Err(PrepareError::StaleRegistry);
            }
            if overrides.len() == previous {
                return Ok(selection);
            }
        }
    }
}

impl CallContext<'_> {
    /// Change only a directly granted child. Calls already admitted keep their
    /// snapshot. A new mutation requires a call in the current revision.
    pub fn set_child(
        &self,
        control: &crate::PluginControl,
        child: &str,
        mounted: bool,
    ) -> Result<TargetReport, ReconcileError> {
        poll_synchronous(self.edit_child(control, child, mounted, false))
    }

    /// Use when the subtree includes asynchronous startup or cleanup.
    pub async fn set_child_async(
        &self,
        control: &crate::PluginControl,
        child: &str,
        mounted: bool,
    ) -> Result<TargetReport, ReconcileError> {
        self.edit_child(control, child, mounted, true).await
    }

    async fn edit_child(
        &self,
        control: &crate::PluginControl,
        child: &str,
        mounted: bool,
        allow_async: bool,
    ) -> Result<TargetReport, ReconcileError> {
        let (kernel, request) = self
            .child_request(control, child, mounted)
            .map_err(ReconcileError::Prepare)?;
        kernel.drive_tree(request, allow_async).await
    }

    fn child_request(
        &self,
        control: &crate::PluginControl,
        child: &str,
        mounted: bool,
    ) -> Result<(Kernel, Request), PrepareError> {
        let ServiceAccess::Committed(generation) = self.access else {
            return Err(PrepareError::InvalidTarget(
                "child changes require an active call".into(),
            ));
        };
        let state = generation
            .state
            .upgrade()
            .ok_or(PrepareError::StaleRegistry)?;
        let state = state.lock().expect("kernel state");
        let scope = state
            .scopes
            .get(generation.scope())
            .ok_or(PrepareError::StaleRegistry)?;
        let mut request = scope.request(generation.scope()).ok_or_else(|| {
            PrepareError::InvalidTarget("child changes require a managed target".into())
        })?;
        let current = scope
            .active
            .as_ref()
            .is_some_and(|g| Arc::ptr_eq(g, generation))
            && generation.parents_current();
        let live = generation.owners.get(self.owner.id).is_some_and(|owner| {
            owner.context.same_instance(self.plugin())
                && generation.provider_available(self.owner.id).is_ok()
        });
        let direct = request.target.child_owner(child) == Some(self.owner.id);
        if !crate::rules::may_edit_child(
            current,
            live,
            direct,
            request.target.reviewed,
            control.belongs_to(self.plugin()),
        ) {
            return Err(if !current || !live {
                PrepareError::StaleRegistry
            } else {
                PrepareError::InvalidTarget(format!(
                    "{} cannot control child {child}",
                    self.owner.id
                ))
            });
        }
        request.edit = Some(ChildEdit {
            owner: self.plugin().clone(),
            child: child.to_string(),
            mounted,
        });
        // This is an explicit proposal. Do not treat a rejected edit as a
        // refresh of a previously accepted target when handing off or retrying.
        request.target = Arc::new((*request.target).clone());
        let core = state.runtime.upgrade().ok_or(PrepareError::StaleRegistry)?;
        Ok((Kernel { core }, request))
    }
}
