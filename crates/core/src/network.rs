//! The separate networks a node can join.

/// Signatures and addresses are bound to one network, so a test payment can
/// never be replayed with real coins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Network {
    Main,
    Test,
    /// A private network on one machine, for development.
    Local,
}

impl Network {
    pub const fn id(self) -> u8 {
        match self {
            Self::Main => 0,
            Self::Test => 1,
            Self::Local => 2,
        }
    }

    /// Written into the first block, so it must never change.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Test => "test",
            Self::Local => "local",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Main, Self::Test, Self::Local].into_iter().find(|network| network.name() == name)
    }

    /// The first letters of every address on this network.
    pub const fn address_prefix(self) -> &'static str {
        match self {
            Self::Main => "zo",
            Self::Test => "tzo",
            Self::Local => "lzo",
        }
    }
}
