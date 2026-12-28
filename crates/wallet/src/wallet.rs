//! The wallet and its file.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    ops::Range,
    path::{Path, PathBuf},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use zero1_core::{
    address::Address,
    amount::Amount,
    encoding::{Decode, Encode},
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    transaction::{KeyChoice, OutPoint, Transaction},
    validation::{COINBASE_MATURITY, check_payment, check_signatures},
};
use zero1_node::control::{Client, ClientError, Coin, Coins, Status};
use zero1_pool::{FeeRate, PoolError};
use zeroize::Zeroizing;

use crate::{
    phrase::to_phrase,
    plan::{Funds, GAP, Plan, PlanError, Target, marker, plan},
    secret::{Cost, Secret},
};

/// How many unused addresses are worked out in advance, so that a new one can be
/// shown without the password.
pub const READY: usize = 5;
/// A signed payment is kept for this many blocks after it took effect. If it is
/// undone within that time, the wallet sends it again.
const KEEP: u64 = 10_000;
/// A node may be this many blocks behind what the wallet saw last, because the
/// newest blocks can be replaced by others.
const TOLERANCE: u64 = 100;
/// Coins that arrived fewer blocks ago could still be taken back rather easily.
const FRESH: u64 = 60;

/// Coins that are gone may come back while the newest blocks are replaced, or
/// while the node still lacks a few. A payment that has failed for longer than
/// this is not sent again, because the owner may have paid in another way.
const SETTLED: u64 = 200;

const VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum Error {
    #[error("there is already a wallet at {0}")]
    Exists(PathBuf),
    #[error("there is no wallet at {0}. The command \"create\" makes one")]
    Missing(PathBuf),
    #[error("another program is using this wallet")]
    InUse,
    #[error("cannot use the wallet's file: {0}")]
    File(#[from] io::Error),
    #[error("the wallet's file is damaged. Its backup phrase can restore it")]
    Damaged,
    #[error("the wallet's file was written by another version of the program")]
    OtherVersion,
    #[error("the password is wrong")]
    WrongPassword,
    #[error("the wallet is locked")]
    Locked,
    #[error("the system random number generator failed")]
    Randomness,
    #[error("the wallet was used with another network than that of the node")]
    OtherNetwork,
    #[error("the node has not caught up with the others yet. Try again later")]
    Behind,
    #[error(
        "{GAP} addresses in a row have not been paid yet. Use one of them again, such as {0}, or \
         the wallet might not find its coins if it has to be restored"
    )]
    TooManyUnpaid(String),
    #[error(transparent)]
    Plan(#[from] PlanError),
    #[error(transparent)]
    Node(#[from] ClientError),
    /// The payment is saved, and it may or may not have arrived.
    #[error(
        "the payment was signed, but the node did not confirm it ({0}). The wallet sends it \
             again the next time it is used. Do not pay a second time"
    )]
    Unconfirmed(ClientError),
    #[error(
        "the node asks for a fee far above the usual one. Do not pay now. If this lasts, \
         something may be wrong with the node, so start it again with a newer version"
    )]
    AbsurdFee,
    #[error("the wallet made a payment that does not follow the rules")]
    Internal,
}

/// The highest fee that a node can ask for, a thousand times the usual one. An ordinary
/// payment then costs 1.5 coins. Whoever got into the node could otherwise burn
/// everything as a fee, or earn it, if nobody looks closely.
const MAX_FEE_RATE: FeeRate = FeeRate(20_000_000);

/// What a wallet needs from a node.
pub trait NodeLink {
    fn status(&mut self) -> Result<Status, ClientError>;
    fn coins(&mut self, network: Network, addresses: &[Address]) -> Result<Coins, ClientError>;
    fn submit_payment(&mut self, payment: &Transaction) -> Result<Hash256, ClientError>;
}

impl NodeLink for Client {
    fn status(&mut self) -> Result<Status, ClientError> {
        self.status()
    }

    fn coins(&mut self, network: Network, addresses: &[Address]) -> Result<Coins, ClientError> {
        self.coins(network, addresses)
    }

    fn submit_payment(&mut self, payment: &Transaction) -> Result<Hash256, ClientError> {
        self.submit_payment(payment)
    }
}

/// How far a payment has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Not in the chain yet. It is sent again whenever the wallet is used.
    Waiting,
    /// It took effect. This was noticed at the given position.
    Done(u64),
    /// Its coins are gone, but not because of it. Either they were spent with
    /// another copy of the wallet, or they were taken back by whoever sent them.
    Failed(u64),
}

/// A payment made with this wallet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub id: String,
    pub to: String,
    /// In smallest units, like the fee.
    pub amount: u64,
    pub fee: u64,
    /// In milliseconds since 1970.
    pub time_ms: u64,
    pub state: State,
    /// The signed payment, for as long as it might be needed again.
    payment: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Contents {
    version: u32,
    network: String,
    secret: Secret,
    /// All addresses worked out so far, in order.
    addresses: Vec<String>,
    /// How many of them were given to someone or used for change.
    used: usize,
    /// The place after the last one that had something when last seen.
    funded: usize,
    /// The network's first block, once a node was asked.
    genesis: Option<String>,
    /// How far the chain was when last seen.
    position: u64,
    /// See [`View::needs_search`].
    #[serde(default)]
    needs_search: bool,
    sent: Vec<Sent>,
}

pub struct Wallet {
    path: PathBuf,
    /// Keeps other programs away for as long as the wallet is open.
    _lock: File,
    contents: Contents,
    network: Network,
    addresses: Vec<Address>,
    seed: Option<Seed>,
}

/// What the wallet has at one moment.
#[derive(Clone, Debug)]
pub struct View {
    pub position: u64,
    pub min_fee_rate: FeeRate,
    /// Whether the node knows too little for the rest to be right.
    pub is_behind: bool,
    /// What can be spent now.
    pub spendable: Vec<Coin>,
    /// Mined less than about 17 minutes ago.
    pub unripe: Vec<Coin>,
    /// Change of payments that are still waiting.
    pub change: Amount,
    /// Waiting payments that the node refused, and why.
    pub refused: Vec<(String, String)>,
    /// Whether there may be more coins that only [`Wallet::search`] can find. The
    /// wallet was restored and no search has worked since, or coins turned up at an
    /// address that it never used, because it is used somewhere else too.
    pub needs_search: bool,
    kept: BTreeSet<usize>,
}

fn sum<'c>(coins: impl IntoIterator<Item = &'c Coin>) -> Amount {
    let amounts = coins.into_iter().map(|coin| coin.entry.output.amount);
    Amount::checked_sum(amounts).unwrap_or(zero1_core::amount::MAX_SUPPLY)
}

impl View {
    pub fn balance(&self) -> Amount {
        sum(&self.spendable)
    }

    pub fn unripe_balance(&self) -> Amount {
        sum(&self.unripe)
    }

    /// The part of the balance that arrived about a minute ago or less.
    pub fn fresh_balance(&self) -> Amount {
        let is_fresh = |coin: &&Coin| self.age(coin) < FRESH && !coin.entry.is_coinbase;
        sum(self.spendable.iter().filter(is_fresh))
    }

    fn age(&self, coin: &Coin) -> u64 {
        self.position.saturating_sub(coin.entry.created_at)
    }
}

/// Makes up the secret of a new wallet.
pub fn new_secret() -> Result<Zeroizing<[u8; 32]>, Error> {
    let mut secret = Zeroizing::new([0; 32]);
    getrandom::fill(&mut *secret).map_err(|_| Error::Randomness)?;
    Ok(secret)
}

impl Wallet {
    /// Makes a new file. It never replaces an old one. With an empty password,
    /// whoever can read the file can take the coins.
    pub fn create(
        path: &Path,
        network: Network,
        secret: &[u8; 32],
        password: &str,
        cost: Cost,
    ) -> Result<Self, Error> {
        if let Some(folder) = path.parent().filter(|folder| !folder.as_os_str().is_empty()) {
            fs::create_dir_all(folder)?;
        }
        let lock = lock(path)?;
        if fs::exists(path)? {
            return Err(Error::Exists(path.to_owned()));
        }
        let contents = Contents {
            version: VERSION,
            network: network.name().into(),
            secret: Secret::new(secret, password, cost)?,
            addresses: Vec::new(),
            used: 0,
            funded: 0,
            genesis: None,
            position: 0,
            needs_search: false,
            sent: Vec::new(),
        };
        let mut wallet = Self {
            path: path.to_owned(),
            _lock: lock,
            contents,
            network,
            addresses: Vec::new(),
            seed: Some(Seed::from_bytes(*secret)),
        };
        wallet.prepare(READY)?;
        wallet.save()?;
        Ok(wallet)
    }

    pub fn open(path: &Path) -> Result<Self, Error> {
        if !fs::exists(path)? {
            return Err(Error::Missing(path.to_owned()));
        }
        let lock = lock(path)?;
        let text = Zeroizing::new(fs::read_to_string(path)?);
        #[derive(Deserialize)]
        struct OnlyVersion {
            version: u32,
        }
        let version: OnlyVersion = serde_json::from_str(&text).map_err(|_| Error::Damaged)?;
        if version.version != VERSION {
            return Err(Error::OtherVersion);
        }
        let contents: Contents = serde_json::from_str(&text).map_err(|_| Error::Damaged)?;
        let network = Network::from_name(&contents.network).ok_or(Error::Damaged)?;
        let read = |text: &String| Address::from_text(text, network).map_err(|_| Error::Damaged);
        let addresses: Vec<_> = contents.addresses.iter().map(read).collect::<Result<_, _>>()?;
        if contents.used > addresses.len() || contents.funded > addresses.len() {
            return Err(Error::Damaged);
        }
        let mut wallet =
            Self { path: path.to_owned(), _lock: lock, contents, network, addresses, seed: None };
        if !wallet.has_password() {
            wallet.unlock("")?;
        }
        Ok(wallet)
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn has_password(&self) -> bool {
        self.contents.secret.is_locked()
    }

    pub fn is_locked(&self) -> bool {
        self.seed.is_none()
    }

    /// Needed before anything that uses the keys.
    pub fn unlock(&mut self, password: &str) -> Result<(), Error> {
        let seed = Seed::from_bytes(*self.contents.secret.open(password)?);
        // If the file was changed by someone, payments to these addresses would
        // go elsewhere.
        if self.addresses.first().is_some_and(|first| seed.derive(0).address() != *first) {
            return Err(Error::Damaged);
        }
        self.seed = Some(seed);
        if self.prepare(self.contents.used + READY)? {
            self.save()?;
        }
        Ok(())
    }

    pub fn phrase(&self, password: &str) -> Result<Zeroizing<String>, Error> {
        Ok(to_phrase(&*self.contents.secret.open(password)?))
    }

    /// Whether the state is unlikely to change by itself. If not, it is too early
    /// to replace a failed payment by another.
    pub fn is_settled(&self, sent: &Sent) -> bool {
        !matches!(sent.state, State::Failed(since) if self.contents.position <= since + SETTLED)
    }

    /// All payments, oldest first.
    pub fn sent(&self) -> &[Sent] {
        &self.contents.sent
    }

    /// The newest address that was given out or used for change. Unlike with
    /// [`Wallet::new_address`], this stays the same until the wallet pays someone.
    pub fn address(&mut self) -> Result<String, Error> {
        match self.contents.used.checked_sub(1) {
            Some(last) => Ok(self.addresses[last].to_text(self.network)),
            None => self.new_address(),
        }
    }

    /// An address that was not used before. [`Error::Locked`] means that new
    /// ones have to be worked out first, see [`Wallet::unlock`].
    pub fn new_address(&mut self) -> Result<String, Error> {
        let used = self.contents.used;
        if used.saturating_sub(self.contents.funded) >= GAP {
            let last = self.addresses[used - 1].to_text(self.network);
            return Err(Error::TooManyUnpaid(last));
        }
        let address = *self.addresses.get(used).ok_or(Error::Locked)?;
        self.contents.used += 1;
        self.save()?;
        Ok(address.to_text(self.network))
    }

    /// Asks the node what the wallet has, and sends payments again that are not
    /// in the chain yet.
    pub fn update(&mut self, node: &mut impl NodeLink) -> Result<View, Error> {
        let status = node.status()?;
        if status.network != self.contents.network
            || self.contents.genesis.as_ref().is_some_and(|known| *known != status.genesis)
        {
            return Err(Error::OtherNetwork);
        }
        let found = node.coins(self.network, &self.addresses)?;
        let is_behind = found.position + TOLERANCE < self.contents.position
            || !status.caught_up && !status.peers.is_empty();
        let mut refused = Vec::new();
        if !is_behind {
            self.contents.genesis = Some(status.genesis);
            self.contents.position = found.position;
            refused = self.follow_payments(node, &found)?;
        }
        let mut view = self.sort_out(found, FeeRate(status.min_fee_rate));
        (view.is_behind, view.refused) = (is_behind, refused);
        if !is_behind {
            let places = self.places();
            let spendable = view.spendable.iter().chain(&view.unripe);
            let funded = spendable.map(|coin| places[&coin.entry.output.address]);
            let last = funded.chain(view.kept.iter().copied()).max();
            self.contents.funded = last.map_or(0, |last| last + 1);
            self.contents.needs_search |= self.contents.funded > self.contents.used;
            self.contents.used = self.contents.used.max(self.contents.funded);
            self.save()?;
        }
        view.needs_search = self.contents.needs_search;
        Ok(view)
    }

    /// Finds out what became of the payments.
    fn follow_payments(
        &mut self,
        node: &mut impl NodeLink,
        found: &Coins,
    ) -> Result<Vec<(String, String)>, Error> {
        let unspent: BTreeSet<OutPoint> = found.coins.iter().map(|coin| coin.outpoint).collect();
        let mut payments = Vec::new();
        for (number, sent) in self.contents.sent.iter().enumerate() {
            if let Some(payment) = &sent.payment {
                payments.push((number, read_payment(payment)?));
            }
        }
        // Whatever exists now, or did before another payment spent it.
        let mut existed = unspent.clone();
        existed.extend(payments.iter().flat_map(|(_, payment)| payment.inputs.iter().copied()));
        let ours: BTreeSet<_> = self.addresses.iter().copied().collect();
        let mut refused = Vec::new();
        for (number, payment) in payments {
            let sent = &mut self.contents.sent[number];
            let left = payment.inputs.iter().filter(|input| unspent.contains(input)).count();
            let has_failed =
                matches!(sent.state, State::Failed(since) if found.position > since + SETTLED);
            if left == payment.inputs.len() && !has_failed {
                sent.state = State::Waiting;
                match node.submit_payment(&payment) {
                    Ok(_) => {}
                    Err(ClientError::Refused(why)) if why == PoolError::Known.to_string() => {}
                    Err(ClientError::Refused(why)) => refused.push((sent.id.clone(), why)),
                    Err(error) => return Err(error.into()),
                }
                continue;
            }
            let txid = payment.txid();
            let mut own = (0..)
                .zip(&payment.outputs)
                .filter(|(_, output)| ours.contains(&output.address))
                .map(|(index, _)| OutPoint { source: txid, index })
                .peekable();
            // It spends all of its coins or none.
            let took_effect = left == 0
                && match (sent.state, own.peek()) {
                    // By now, another copy of the wallet may have spent the change.
                    (State::Done(_), _) => true,
                    (_, None) => !has_failed,
                    _ => own.any(|output| existed.contains(&output)),
                };
            let since = match sent.state {
                State::Done(since) if took_effect => since,
                State::Failed(since) if !took_effect => since,
                _ => found.position,
            };
            sent.state = if took_effect { State::Done(since) } else { State::Failed(since) };
            if found.position > since + KEEP {
                sent.payment = None;
            }
        }
        Ok(refused)
    }

    /// Tells apart what can be spent and what cannot.
    fn sort_out(&self, found: Coins, min_fee_rate: FeeRate) -> View {
        let places = self.places();
        let mut view = View {
            position: found.position,
            min_fee_rate,
            is_behind: false,
            spendable: Vec::new(),
            unripe: Vec::new(),
            change: Amount::ZERO,
            refused: Vec::new(),
            needs_search: false,
            kept: BTreeSet::new(),
        };
        let mut reserved = BTreeSet::new();
        for sent in self.contents.sent.iter().filter(|sent| sent.state == State::Waiting) {
            // Checked when the payments were followed.
            let Some(Ok(payment)) = sent.payment.as_deref().map(read_payment) else { continue };
            reserved.extend(payment.inputs);
            for output in payment.outputs {
                if let Some(place) = places.get(&output.address) {
                    view.kept.insert(*place);
                    if output.amount != marker() {
                        view.change = view.change.checked_add(output.amount).unwrap_or(view.change);
                    }
                }
            }
        }
        for coin in found.coins {
            let Some(place) = places.get(&coin.entry.output.address) else { continue };
            if reserved.contains(&coin.outpoint) {
                continue;
            }
            if coin.entry.output.amount == marker() {
                view.kept.insert(*place);
            } else if coin.entry.is_coinbase && view.age(&coin) < COINBASE_MATURITY {
                view.kept.insert(*place);
                view.unripe.push(coin);
            } else {
                view.spendable.push(coin);
            }
        }
        view
    }

    fn places(&self) -> BTreeMap<Address, usize> {
        self.addresses.iter().enumerate().map(|(place, address)| (*address, place)).collect()
    }

    /// Prepares a payment without making it. `times` is how many times the
    /// lowest fee to pay.
    pub fn plan(&self, view: &View, target: Target, times: u64) -> Result<Plan, Error> {
        if view.is_behind {
            return Err(Error::Behind);
        }
        if self.addresses.len() <= self.contents.used {
            return Err(Error::Locked);
        }
        if view.min_fee_rate > MAX_FEE_RATE {
            return Err(Error::AbsurdFee);
        }
        let funds = Funds {
            coins: &view.spendable,
            kept: &view.kept,
            addresses: &self.addresses,
            used: self.contents.used,
        };
        let rate = FeeRate(view.min_fee_rate.0.saturating_mul(times.max(1)));
        Ok(plan(&funds, target, rate)?)
    }

    /// The address for [`Target::Combine`]. It counts as used only once a
    /// payment to it is made.
    pub fn next_address(&self) -> Result<Address, Error> {
        self.addresses.get(self.contents.used).copied().ok_or(Error::Locked)
    }

    /// Signs a payment and sends it. Returns its id.
    pub fn pay(
        &mut self,
        node: &mut impl NodeLink,
        plan: Plan,
        to: Address,
    ) -> Result<String, Error> {
        let Plan { mut payment, spent, amount, fee, uses_next } = plan;
        // The addresses in the file are not protected by the password. So those
        // that get change are worked out again, in case someone replaced them.
        let places = self.places();
        let outputs = payment.outputs.iter().map(|output| output.address);
        let mut ours: BTreeSet<_> =
            outputs.filter(|address| places.contains_key(address)).collect();
        ours.extend(spent.iter().map(|output| output.address));
        let keys = self.keys(&ours)?;
        if !keys.iter().map(KeySet::address).eq(ours) {
            return Err(Error::Damaged);
        }
        let keys: Vec<_> = keys.iter().collect();
        payment
            .sign(self.network, &spent, &keys, KeyChoice::Primary)
            .map_err(|_| Error::Internal)?;
        // Nobody else would accept a wrong one, but the wallet would wait for it.
        let total = Amount::checked_sum(spent.iter().map(|output| output.amount));
        let paid = Amount::checked_sum(payment.outputs.iter().map(|output| output.amount));
        let left = total.zip(paid).and_then(|(total, paid)| total.checked_sub(paid));
        let is_right = check_payment(&payment).is_ok()
            && check_signatures(&payment, self.network, &spent).is_ok();
        if left != Some(fee) || !is_right {
            return Err(Error::Internal);
        }

        // Saved first. If this program or the node now stops at any point, the
        // wallet still knows that these coins may be spent.
        let id = payment.txid().to_string();
        let (used, funded) = (self.contents.used, self.contents.funded);
        self.contents.sent.push(Sent {
            id: id.clone(),
            to: to.to_text(self.network),
            amount: amount.units(),
            fee: fee.units(),
            time_ms: now_ms(),
            state: State::Waiting,
            payment: Some(hex::encode(payment.to_bytes())),
        });
        if uses_next {
            self.contents.used += 1;
            self.contents.funded = self.contents.used;
        }
        if let Err(error) = self.save() {
            // Its owner hears that it did not work, so it must not be sent later.
            self.contents.sent.pop();
            (self.contents.used, self.contents.funded) = (used, funded);
            return Err(error);
        }
        match node.submit_payment(&payment) {
            Ok(_) => {}
            Err(ClientError::Refused(why)) => {
                // Nobody else has seen it.
                self.contents.sent.pop();
                self.contents.funded = funded;
                self.save()?;
                return Err(ClientError::Refused(why).into());
            }
            Err(error) => return Err(Error::Unconfirmed(error)),
        }
        // The payment is made, so an error here must not look as if it was not.
        // Whatever is missing is worked out again next time.
        if matches!(self.prepare(self.contents.used + READY), Ok(true)) {
            let _ = self.save();
        }
        Ok(id)
    }

    /// Derives the keys of these addresses.
    fn keys(&self, addresses: &BTreeSet<Address>) -> Result<Vec<KeySet>, Error> {
        let seed = self.seed.as_ref().ok_or(Error::Locked)?;
        let places = self.places();
        let found = addresses.iter().map(|address| places.get(address).copied());
        let found: Vec<_> = found.collect::<Option<_>>().ok_or(Error::Damaged)?;
        Ok(in_parallel(found, |place| seed.derive(place as u64)))
    }

    /// Notes that this wallet existed before, so that [`View::needs_search`] stays
    /// set until a search has worked. That may have to wait for the node.
    pub fn set_restored(&mut self) -> Result<(), Error> {
        self.contents.needs_search = true;
        self.save()
    }

    /// See [`View::needs_search`]. Until then, a new address may be one that was used
    /// before.
    pub fn needs_search(&self) -> bool {
        self.contents.needs_search
    }

    /// Looks for addresses of this wallet that have coins, beyond those that it
    /// knows. Needed after restoring it from its phrase. `report` is told how
    /// many addresses were tried.
    pub fn search(
        &mut self,
        node: &mut impl NodeLink,
        mut report: impl FnMut(usize),
    ) -> Result<View, Error> {
        // A node without connections cannot know whether there is more, unless the
        // network is only on this computer.
        if self.network != Network::Local && node.status()?.peers.is_empty() {
            return Err(Error::Behind);
        }
        loop {
            let mut view = self.update(node)?;
            if view.is_behind {
                return Err(Error::Behind);
            }
            report(self.addresses.len());
            let wanted = self.contents.funded + GAP;
            if !self.prepare(wanted)? {
                (view.needs_search, self.contents.needs_search) = (false, false);
                self.save()?;
                return Ok(view);
            }
            self.save()?;
        }
    }

    /// Works out addresses until there are `count`. Returns whether any were
    /// missing.
    fn prepare(&mut self, count: usize) -> Result<bool, Error> {
        let missing = self.addresses.len()..count;
        if missing.is_empty() {
            return Ok(false);
        }
        let seed = self.seed.as_ref().ok_or(Error::Locked)?;
        let new = derive(seed, missing);
        self.contents.addresses.extend(new.iter().map(|address| address.to_text(self.network)));
        self.addresses.extend(new);
        Ok(true)
    }

    /// Replaces the file in one step. So it is never half written.
    fn save(&self) -> Result<(), Error> {
        let mut text = Zeroizing::new(Vec::new());
        serde_json::to_writer_pretty(&mut *text, &self.contents).map_err(|_| Error::Internal)?;
        let new = with_ending(&self.path, ".new");
        // It may be left over from a crash.
        match fs::remove_file(&new) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&new)?;
        file.write_all(&text)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&new, &self.path)?;
        // Without this, the new name might not survive a power failure.
        #[cfg(unix)]
        if let Some(folder) = self.path.parent() {
            let folder = if folder.as_os_str().is_empty() { Path::new(".") } else { folder };
            File::open(folder)?.sync_all()?;
        }
        Ok(())
    }
}

fn derive(seed: &Seed, places: Range<usize>) -> Vec<Address> {
    in_parallel(places.collect(), |place| seed.derive(place as u64).address())
}

/// Working out keys takes a fifth of a second each.
fn in_parallel<T: Send>(places: Vec<usize>, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = thread::available_parallelism().map_or(1, usize::from);
    let part = places.len().div_ceil(threads).max(1);
    let work = &work;
    thread::scope(|scope| {
        let parts: Vec<_> = places
            .chunks(part)
            .map(|part| scope.spawn(move || part.iter().map(|place| work(*place)).collect()))
            .collect();
        parts
            .into_iter()
            .flat_map(|part| -> Vec<T> { part.join().expect("deriving keys cannot fail") })
            .collect()
    })
}

fn read_payment(text: &str) -> Result<Transaction, Error> {
    let bytes = hex::decode(text).map_err(|_| Error::Damaged)?;
    Transaction::from_bytes(&bytes).map_err(|_| Error::Damaged)
}

fn with_ending(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(ending);
    name.into()
}

fn lock(path: &Path) -> Result<File, Error> {
    let mut options = OpenOptions::new();
    let file = options.create(true).truncate(false).write(true).open(with_ending(path, ".lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(Error::InUse),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}
