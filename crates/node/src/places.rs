//! Where to find things if not told otherwise: the files of each network, which
//! the programs have to agree on, and its first nodes.

use std::{env, net::SocketAddr, path::PathBuf};

use zero1_core::network::Network;

/// Nodes of the public test network that new ones ask for others, such as
/// `203.0.113.5:10102` or `first.example.org:10102`. They should belong to
/// different people, because a new node believes them until it finds more.
const FIRST_TEST_NODES: &[&str] = &[];

/// Nodes to call when no other can be reached, see [`Config::first_nodes`].
///
/// [`Config::first_nodes`]: crate::Config::first_nodes
pub fn first_nodes(network: Network) -> Vec<String> {
    match network {
        Network::Test => FIRST_TEST_NODES.iter().map(|node| node.to_string()).collect(),
        Network::Main | Network::Local => Vec::new(),
    }
}

/// Where a node takes connections. Those of a local network come only from this
/// computer. On a network with strangers, a node takes none unless its owner
/// wants it to be public.
pub fn default_listen(network: Network, is_public: bool) -> Option<SocketAddr> {
    match network {
        Network::Local => Some(([127, 0, 0, 1], 10_101).into()),
        Network::Main | Network::Test => is_public.then_some(([0, 0, 0, 0], 10_102).into()),
    }
}

/// Reads the option that says which network to use.
pub fn network_option(name: &str) -> Result<Network, String> {
    match Network::from_name(name) {
        Some(Network::Main) => Err("there is no main network yet".into()),
        Some(network) => Ok(network),
        None => Err(format!("{name} is not a network. Use local or test")),
    }
}

/// Reads an option that is either on or off.
pub fn yes_or_no(option: &str, value: &str) -> Result<bool, String> {
    match value {
        "yes" => Ok(true),
        "no" => Ok(false),
        other => Err(format!("{option} takes yes or no, not {other}")),
    }
}

/// The folder of the node. `None` if the system does not say where home is.
pub fn node_folder(network: Network) -> Option<PathBuf> {
    Some(env::home_dir()?.join(".0101").join(network.name()))
}

pub fn wallet_file(network: Network) -> Option<PathBuf> {
    Some(env::home_dir()?.join(".0101").join(format!("{}-wallet.json", network.name())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_is_reachable_without_having_agreed() {
        for network in [Network::Test, Network::Main] {
            assert_eq!(default_listen(network, false), None);
            assert!(default_listen(network, true).unwrap().ip().is_unspecified());
        }
        for is_public in [false, true] {
            assert!(default_listen(Network::Local, is_public).unwrap().ip().is_loopback());
        }
    }
}
