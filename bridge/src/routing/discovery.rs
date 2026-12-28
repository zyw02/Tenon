//! Bridge owns the discovery component. A profile supplies data only. The
//! component runs in the node's scope, independent of all dynamic images.
//! Both built-in and legacy image entrypoints share these implementations.
use super::{Manifest, NodeBuilder, NodeSourceService, Result, host};
use serde::Deserialize;

#[path = "../../plugins/discovery-kubernetes/src/client.rs"]
mod client;
#[path = "../../plugins/discovery-static/src/source.rs"]
mod fixed;
#[path = "../../plugins/discovery-kubernetes/src/source.rs"]
mod kubernetes;
#[path = "../../plugins/discovery-kubernetes/src/selection.rs"]
mod selection;
#[cfg(test)]
#[path = "../../plugins/discovery-kubernetes/src/tests.rs"]
mod selection_tests;

/// A fixed peer list or a Kubernetes EndpointSlice selection. Discovery
/// cannot provision trust, routes, service permissions or directory access.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct NodeDiscovery(Mode);

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Mode {
    Static(fixed::Config),
    Kubernetes(selection::Settings),
}

impl NodeDiscovery {
    /// Include this resident component in the node's target and use the same
    /// ID when following its private NodeSourceService.
    pub const ID: &'static str = "bridge.discovery";

    /// Shared-file test profiles may only dial fixed loopback addresses.
    pub fn loopback_only(&self) -> bool {
        let Mode::Static(config) = &self.0 else {
            return false;
        };
        fixed::Inventory::try_from(config.clone()).is_ok_and(|inventory| {
            inventory.0.nodes.iter().all(|node| {
                node.address.as_ref().is_none_or(|addr| {
                    addr.parse::<std::net::SocketAddr>()
                        .is_ok_and(|a| a.ip().is_loopback())
                })
            })
        })
    }

    pub fn requires_blocking_pool(&self) -> bool {
        matches!(self.0, Mode::Kubernetes(_))
    }

    /// Check the profile without reading environment variables or credentials.
    /// The source opens mounted files only on activation and subsequent reads.
    pub fn validate(&self, local: &str) -> Result<()> {
        match &self.0 {
            Mode::Static(config) => {
                let inventory = fixed::Inventory::try_from(config.clone())?;
                if inventory.0.nodes.iter().any(|peer| peer.id == local) {
                    return Err("a static peer cannot be the local node".into());
                }
            }
            Mode::Kubernetes(settings) => {
                if !settings.local.is_empty() {
                    return Err("Kubernetes discovery uses the Bridge node ID as local".into());
                }
                let mut settings = settings.clone();
                settings.local = local.to_owned();
                settings.validate()?;
                if let selection::Cluster::Explicit {
                    server,
                    server_name,
                    ca_file,
                    token_file,
                } = &settings.cluster
                {
                    client::check_endpoint(server)?;
                    if let Some(name) = server_name {
                        rustls::pki_types::ServerName::try_from(name.as_str())
                            .map_err(|_| "invalid API name")?;
                    }
                    if !ca_file.is_absolute() || !token_file.is_absolute() {
                        return Err("Kubernetes credential paths must be absolute".into());
                    }
                }
            }
        }
        Ok(())
    }

    /// Registration performs no network I/O. A fresh activation always owns a
    /// fresh revision cursor, permit and task scope, including after restart.
    pub fn register(&self, builder: &mut NodeBuilder) -> Result<()> {
        self.validate(&builder.id)?;
        let manifest = Manifest::new(Self::ID).provide::<NodeSourceService>(0);
        match &self.0 {
            Mode::Static(config) => {
                let inventory = fixed::Inventory::try_from(config.clone())?;
                host::register(builder.kernel(), manifest, move |ctx| {
                    ctx.provide::<NodeSourceService>(inventory.clone())
                })?;
            }
            Mode::Kubernetes(settings) => {
                let mut settings = settings.clone();
                settings.local.clone_from(&builder.id);
                host::register(builder.kernel(), manifest, move |ctx| {
                    ctx.provide::<NodeSourceService>(kubernetes::Discovery::new(settings.clone())?)
                })?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sdk::host::Target;
    use serde_json::json;

    #[tokio::test]
    async fn resident_source_is_owned_by_the_bridge_activation() -> Result<()> {
        let source: NodeDiscovery = serde_json::from_value(json!({
            "kind": "static",
            "nodes": [{"id": "worker", "incarnation": "v1", "address":"127.0.0.1:3012"}]
        }))?;
        assert!(!source.requires_blocking_pool());
        assert!(source.validate("worker").is_err());
        let mut builder = NodeBuilder::new("reader", "test");
        source.register(&mut builder)?;
        let target = || Target::from_ids(&[NodeDiscovery::ID]);
        let node = builder.start(target()).await?;
        let get = || node.kernel().service::<NodeSourceService>(node.scope());
        let first = get().ok_or("missing discovery source")?;
        let client = NodeSourceService::bind(&first);
        let view = client.next(0).await?.ok_or("missing initial snapshot")?;
        assert_eq!(view.revision, 1);
        assert_eq!(view.nodes.len(), 1);
        assert_eq!(view.nodes[0].address.as_deref(), Some("127.0.0.1:3012"));
        node.set_target(Target::default()).await?;
        assert!(get().is_none());
        node.set_target(target()).await?;
        assert!(client.next(0).await.is_err());
        let fresh = get().ok_or("missing reactivated source")?;
        assert_eq!(NodeSourceService::bind(&fresh).next(0).await?, Some(view));
        Ok(())
    }

    #[test]
    fn invalid_inventory_cannot_extend_permissions_or_alias_a_peer() -> Result<()> {
        let peer = json!({"id":"worker","incarnation":"v1"});
        let duplicate: NodeDiscovery = serde_json::from_value(json!({
            "kind":"static", "nodes":[peer,peer]
        }))?;
        assert!(duplicate.validate("reader").is_err());
        assert!(
            serde_json::from_value::<NodeDiscovery>(json!({
                "kind":"static", "nodes":[peer], "exports":["work"]
            }))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn kubernetes_checks_configuration_without_opening_files() -> Result<()> {
        let mut profile = json!({
            "kind":"kubernetes", "namespace":"lab", "service":"workers", "port":"bridge",
            "cluster":{"kind":"explicit", "server":"https://127.0.0.1:443",
                       "ca_file":"/not-mounted/ca", "token_file":"/not-mounted/token"}
        });
        let source: NodeDiscovery = serde_json::from_value(profile.clone())?;
        assert!(source.requires_blocking_pool());
        source.validate("reader")?;
        assert!(source.validate("not a pod name").is_err());
        let mut bad_name = profile.clone();
        bad_name["cluster"]["server_name"] = json!("not a host");
        assert!(
            serde_json::from_value::<NodeDiscovery>(bad_name)?
                .validate("reader")
                .is_err()
        );
        profile["local"] = json!("other");
        let other: NodeDiscovery = serde_json::from_value(profile)?;
        assert!(other.validate("reader").is_err());
        Ok(())
    }
}
