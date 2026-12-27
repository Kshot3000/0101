//! Where the programs keep the files of each network, if not told otherwise.
//! They have to agree on this to find each other.

use std::{env, path::PathBuf};

use zero1_core::network::Network;

/// Reads the option that says which network to use.
pub fn network_option(name: &str) -> Result<Network, String> {
    match Network::from_name(name) {
        Some(Network::Main) => Err("there is no main network yet".into()),
        Some(network) => Ok(network),
        None => Err(format!("{name} is not a network. Use local or test")),
    }
}

/// The folder of the node. `None` if the system does not say where home is.
pub fn node_folder(network: Network) -> Option<PathBuf> {
    Some(env::home_dir()?.join(".0101").join(network.name()))
}

pub fn wallet_file(network: Network) -> Option<PathBuf> {
    Some(env::home_dir()?.join(".0101").join(format!("{}-wallet.json", network.name())))
}
