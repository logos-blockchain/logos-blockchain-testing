use rand::{
    rng,
    seq::{IndexedRandom as _, SliceRandom as _},
};

use super::inventory::NodeInventory;
use crate::scenario::{Application, DynError};

/// Collection of API clients for the node set.
pub struct NodeClients<E: Application> {
    inventory: NodeInventory<E>,
}

impl<E: Application> Default for NodeClients<E> {
    fn default() -> Self {
        Self {
            inventory: NodeInventory::default(),
        }
    }
}

impl<E: Application> Clone for NodeClients<E> {
    fn clone(&self) -> Self {
        Self {
            inventory: self.inventory.clone(),
        }
    }
}

impl<E: Application> NodeClients<E> {
    #[must_use]
    /// Build clients from preconstructed vectors.
    pub fn new(nodes: Vec<E::NodeClient>) -> Self {
        Self {
            inventory: NodeInventory::from_clients(nodes),
        }
    }

    #[must_use]
    /// Immutable client snapshot at the current moment.
    ///
    /// This clones the current vector so callers can iterate across `.await`
    /// boundaries without holding the internal lock.
    pub fn snapshot(&self) -> Vec<E::NodeClient> {
        self.inventory.snapshot_clients()
    }

    /// Execute a synchronous read against the current client slice.
    ///
    /// Prefer this over `snapshot()` when no async boundary is involved.
    pub fn with_clients<R>(&self, f: impl FnOnce(&[E::NodeClient]) -> R) -> R {
        self.inventory.with_clients(f)
    }

    #[must_use]
    /// Choose a random client from the current snapshot.
    pub fn random_client(&self) -> Option<E::NodeClient> {
        self.with_clients(|clients| clients.choose(&mut rng()).cloned())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inventory.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inventory.is_empty()
    }

    #[must_use]
    /// Convenience wrapper for fan-out queries.
    pub const fn cluster_client(&self) -> ClusterClient<'_, E> {
        ClusterClient::new(self)
    }

    pub fn add_node(&self, client: E::NodeClient) {
        self.inventory.add_client(client);
    }

    /// Replaces the client stored at `index` in place, preserving the
    /// inventory length.
    ///
    /// Deployers use this after node restarts so the shared inventory keeps
    /// one entry per node instead of accumulating stale duplicates. Returns
    /// `false` when no client exists at `index`.
    pub fn replace_node(&self, index: usize, client: E::NodeClient) -> bool {
        self.inventory.replace_client(index, client)
    }

    pub fn clear(&self) {
        self.inventory.clear();
    }

    fn shuffled_snapshot(&self) -> Vec<E::NodeClient> {
        let mut clients = self.snapshot();
        clients.shuffle(&mut rng());
        clients
    }
}

pub struct ClusterClient<'a, E: Application> {
    node_clients: &'a NodeClients<E>,
}

impl<'a, E: Application> ClusterClient<'a, E> {
    #[must_use]
    pub const fn new(node_clients: &'a NodeClients<E>) -> Self {
        Self { node_clients }
    }

    pub async fn try_all_clients<Value, ErrorType, Fut>(
        &self,
        mut f: impl for<'b> FnMut(&'b E::NodeClient) -> Fut + Send,
    ) -> Result<Value, DynError>
    where
        for<'b> Fut: Future<Output = Result<Value, ErrorType>> + Send + 'b,
        ErrorType: Into<DynError>,
    {
        // Snapshot once so retries can await without holding the internal lock.
        let clients = self.node_clients.shuffled_snapshot();

        if clients.is_empty() {
            return Err("cluster client has no api clients".into());
        }

        let mut last_error = None;
        for client in &clients {
            match f(client).await {
                Ok(value) => return Ok(value),
                Err(error) => last_error = Some(error.into()),
            }
        }

        if let Some(error) = last_error {
            return Err(error);
        }

        Err("cluster client exhausted all nodes".into())
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use async_trait::async_trait;

    use super::NodeClients;
    use crate::{scenario::Application, topology::NodeCountTopology};

    struct TestApp;

    #[async_trait]
    impl Application for TestApp {
        type Deployment = NodeCountTopology;
        type NodeClient = u8;
        type NodeConfig = ();
    }

    #[test]
    fn cloned_client_sets_share_live_inventory() {
        let clients = NodeClients::<TestApp>::new(vec![1, 2]);
        let clone = clients.clone();

        clone.add_node(3);
        assert_eq!(clients.snapshot(), vec![1, 2, 3]);
        assert_eq!(clients.len(), 3);

        clients.clear();
        assert!(clone.is_empty());
    }

    #[test]
    fn replace_node_swaps_in_place_and_rejects_missing_slots() {
        let clients = NodeClients::<TestApp>::new(vec![1, 2]);

        assert!(clients.replace_node(1, 9));
        assert_eq!(clients.snapshot(), vec![1, 9]);
        assert_eq!(clients.len(), 2);

        assert!(!clients.replace_node(2, 7));
        assert_eq!(clients.snapshot(), vec![1, 9]);
    }

    #[tokio::test]
    async fn cluster_client_tries_nodes_until_one_succeeds() {
        let clients = NodeClients::<TestApp>::new(vec![1, 2, 3]);

        let result = clients
            .cluster_client()
            .try_all_clients(|client| {
                let client = *client;
                async move {
                    if client == 2 {
                        Ok(client)
                    } else {
                        Err(io::Error::other(format!("node {client} unavailable")))
                    }
                }
            })
            .await
            .expect("one client should succeed");

        assert_eq!(result, 2);
    }

    #[tokio::test]
    async fn cluster_client_rejects_an_empty_inventory() {
        let clients = NodeClients::<TestApp>::default();

        let error = clients
            .cluster_client()
            .try_all_clients(|_| async { Ok::<_, io::Error>(()) })
            .await
            .expect_err("empty inventory must fail");

        assert_eq!(error.to_string(), "cluster client has no api clients");
    }
}
