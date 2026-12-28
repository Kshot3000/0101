//! What the window shows and what happens when people press something.

use std::{
    ops::ControlFlow,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use eframe::egui::{
    CentralPanel, Context, Frame, Grid, Id, Key, Margin, Modal, Panel, RichText, ScrollArea,
    TextEdit, Ui, vec2,
};
use zero1_core::{address::Address, amount::Amount};
use zero1_miner::duration;
use zero1_wallet::{from_phrase, new_secret, to_phrase};
use zeroize::Zeroizing;

use crate::{
    backend::{
        Backend, Command, Event, Mining, NodeState, Payment, Progress, Purse, Quote, Stage, State,
        WalletState,
    },
    look,
};

/// The words that people have to type in again, counted from 1.
const CHECKED: [usize; 3] = [3, 11, 20];

type Secret = Zeroizing<[u8; 32]>;
type Text = Zeroizing<String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Home,
    Send,
    Receive,
    More,
}

/// The way to the first wallet.
enum Setup {
    Welcome,
    Words { secret: Secret, phrase: Text },
    Check { secret: Secret, phrase: Text, answers: [Text; 3], problem: Option<String> },
    Restore { phrase: Text, problem: Option<String> },
    Password { secret: Secret, is_old: bool, first: Text, again: Text, problem: Option<String> },
}

/// Something that has to be dealt with before anything else.
enum Dialog {
    Password { then: Command, password: Text, was_wrong: bool },
    Confirm(Quote),
    Combine(Amount),
    Phrase(Text),
    Message { title: &'static str, text: String },
}

pub struct App {
    backend: Backend,
    place: Place,
    setup: Setup,
    dialog: Option<Dialog>,
    to: String,
    amount: String,
    everything: bool,
    /// What is wrong with the address or the amount.
    send_problem: Option<String>,
    /// Whether to earn something as a volunteer.
    wants_reward: bool,
    /// Whether the address was just copied.
    copied: Option<String>,
}

impl App {
    /// [`look::set_up`] has to be called before.
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            place: Place::Home,
            setup: Setup::Welcome,
            dialog: None,
            to: String::new(),
            amount: String::new(),
            everything: false,
            send_problem: None,
            wants_reward: true,
            copied: None,
        }
    }

    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    /// Empties the fields for a payment.
    pub fn clear_payment(&mut self) {
        (self.to, self.amount, self.everything) = (String::new(), String::new(), false);
    }

    pub fn show(&mut self, ui: &mut Ui) {
        while let Some(event) = self.backend.next_event() {
            self.handle(event);
        }
        let state = self.backend.state();
        // So that "a minute ago" does not get too old.
        ui.ctx().request_repaint_after(Duration::from_secs(20));
        self.show_top(ui, &state);
        let frame = Frame::new().fill(look::PEACH).inner_margin(Margin::same(20));
        CentralPanel::default().frame(frame).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| match &state.wallet {
                WalletState::Unknown => {
                    look::waiting(ui);
                }
                WalletState::Missing => self.show_setup(ui, &state),
                WalletState::Unusable(why) => {
                    look::heading(ui, "The wallet cannot be opened");
                    ui.label(why);
                }
                WalletState::Open(purse) => {
                    // Forgets the words and the password.
                    self.setup = Setup::Welcome;
                    match self.place {
                        Place::Home => self.show_home(ui, &state, purse),
                        Place::Send => self.show_send(ui, &state, purse),
                        Place::Receive => self.show_receive(ui, &state, purse),
                        Place::More => self.show_more(ui, &state),
                    }
                }
            });
        });
        self.show_dialog(ui.ctx(), &state);
    }

    fn handle(&mut self, event: Event) {
        let message = |title, text: &str| Some(Dialog::Message { title, text: text.into() });
        match event {
            Event::Created | Event::Done => {}
            Event::Reviewed(quote) => self.dialog = Some(Dialog::Confirm(quote)),
            Event::ShouldCombine { possible } => self.dialog = Some(Dialog::Combine(possible)),
            Event::Paid => {
                self.clear_payment();
                let text = "It usually takes effect within a few seconds. You can follow it \
                            below \"Your payments\".";
                self.dialog = message("Sent", text);
            }
            Event::Unconfirmed => {
                // Nothing should invite people to pay a second time.
                self.clear_payment();
                let text = "The node did not answer, so the payment may still be on its way. \
                            Do not pay again. The wallet keeps sending it until it arrives, and \
                            you can follow it below \"Your payments\".";
                self.dialog = message("Not confirmed yet", text);
            }
            Event::Phrase(phrase) => self.dialog = Some(Dialog::Phrase(phrase)),
            Event::Locked { then, was_wrong } => {
                let password = Text::default();
                self.dialog = Some(Dialog::Password { then: *then, password, was_wrong });
            }
            Event::Failed(why) => self.dialog = message("That did not work", &why),
        }
    }

    fn show_top(&mut self, ui: &mut Ui, state: &State) {
        let margin = Margin { left: 20, right: 20, top: 18, bottom: 0 };
        let frame = Frame::new().fill(look::PLUM).inner_margin(margin);
        Panel::top("top").frame(frame).show_separator_line(false).show(ui, |ui| {
            ui.horizontal(|ui| {
                look::sign(ui, matches!(state.mining, Mining::On { .. }));
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let line = |ui: &mut Ui, text: String| {
                        ui.label(RichText::new(text).color(look::PEACH).size(15.0));
                    };
                    let is_shared = self.backend.is_shared();
                    let name = if is_shared { "Test network" } else { "Private test network" };
                    line(ui, name.into());
                    match &state.node {
                        NodeState::Starting => line(ui, "Starting the node".into()),
                        NodeState::Running { blocks, connections, .. } => {
                            let mut text = format!("{} blocks", grouped(*blocks));
                            if is_shared {
                                let plural = if *connections == 1 { "" } else { "s" };
                                text += &format!(", {connections} connection{plural}");
                            }
                            line(ui, text);
                        }
                        NodeState::Failed(why) => line(ui, format!("The node cannot run: {why}")),
                    }
                });
            });
            ui.add_space(12.0);
            if !matches!(state.wallet, WalletState::Open(_)) {
                return;
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (place, name) in [
                    (Place::Home, "Home"),
                    (Place::Send, "Send"),
                    (Place::Receive, "Receive"),
                    (Place::More, "More"),
                ] {
                    if look::tab(ui, name, self.place == place).clicked() {
                        self.place = place;
                    }
                }
            });
        });
    }

    // Setting up a wallet.

    fn show_setup(&mut self, ui: &mut Ui, state: &State) {
        let is_free = state.working.is_none();
        let next = match &mut self.setup {
            Setup::Welcome => {
                show_welcome(ui, self.backend.is_shared(), self.backend.has_private_wallet())
            }
            Setup::Words { secret, phrase } => show_words(ui, secret, phrase),
            Setup::Check { secret, phrase, answers, problem } => {
                show_check(ui, secret, phrase, answers, problem)
            }
            Setup::Restore { phrase, problem } => show_restore(ui, phrase, problem),
            Setup::Password { secret, is_old, first, again, problem } => {
                match show_password(ui, *is_old, first, again, problem, is_free) {
                    Some(ControlFlow::Break(())) => Some(Setup::Welcome),
                    Some(ControlFlow::Continue(())) => {
                        self.backend.send(Command::Create {
                            secret: secret.clone(),
                            password: first.clone(),
                            is_old: *is_old,
                        });
                        None
                    }
                    None => None,
                }
            }
        };
        if let Some(next) = next {
            self.setup = next;
        }
        show_working(ui, state);
    }

    // The places to go to.

    fn show_home(&mut self, ui: &mut Ui, state: &State, purse: &Purse) {
        let mut funds = purse.funds;
        if let NodeState::Running { progress, blocks, .. } = &state.node {
            show_progress(ui, *progress);
            let is_joining = matches!(progress, Progress::Headers(_) | Progress::Coins(_));
            if is_joining || *blocks == 0 && *progress != Progress::UpToDate {
                // Nothing is known yet, and "0 coins" would frighten people.
                funds = None;
            }
        }
        look::card(ui, |ui| {
            look::quiet(ui, "You have");
            let coins = funds.map(|funds| format!("{} coins", in_coins(funds.spendable)));
            let coins = coins.unwrap_or("Counting".into());
            ui.label(RichText::new(coins).size(36.0).family(look::bold()));
            if let Some(funds) = funds {
                for (amount, meaning) in [
                    (funds.fresh, "of these arrived less than a minute ago"),
                    (funds.change, "more are change of a payment on its way"),
                    (funds.unripe, "more were mined and can be spent within 17 minutes"),
                ] {
                    if amount != Amount::ZERO {
                        look::quiet(ui, format!("{} {meaning}", in_coins(amount)));
                    }
                }
            }
            if purse.needs_search {
                look::problem(ui, "There may be more coins. Look for them under \"More\".");
            }
            if let Some(why) = &purse.problem {
                look::problem(ui, why);
            }
        });
        look::card(ui, |ui| self.show_mining(ui, state));
        look::quiet(
            ui,
            if self.backend.is_shared() {
                "This network is for testing. Its coins have no value."
            } else {
                "This is a private network. These coins exist only on this computer, to try \
                 things out, and have no value."
            },
        );
    }

    fn show_mining(&mut self, ui: &mut Ui, state: &State) {
        look::heading(ui, "Mining");
        match &state.mining {
            Mining::Off => {
                ui.label(
                    "Earn coins with this computer. Mining gives way to other programs and \
                     stops when you close this window.",
                );
            }
            Mining::Preparing => {
                ui.label("Getting ready. This can take a minute.");
            }
            Mining::Waiting(why) => {
                ui.label(*why);
            }
            Mining::On { speed: None, .. } => {
                ui.label("Mining. Measuring the speed.");
            }
            Mining::On { speed: Some(speed), pace, .. } => {
                let speed = grouped(speed.round() as u64);
                ui.label(format!("{speed} tries per second"));
                if let Some(pace) = pace {
                    let text = match *pace < 1.0 {
                        true => "More than one block per second".into(),
                        false => format!("About one block every {}", duration(*pace)),
                    };
                    look::quiet(ui, text);
                }
            }
            Mining::Stopping => {
                ui.label("Stopping.");
            }
            Mining::Failed(why) => {
                look::problem(ui, format!("Mining has stopped: {why}."));
            }
        }
        if matches!(state.mining, Mining::On { is_light: true, .. }) {
            look::quiet(
                ui,
                "This is slow because less than 2.8 GB of memory was free. To go faster, close \
                 other programs, then stop and start again.",
            );
        }
        if state.found > 0 {
            let plural = if state.found == 1 { "" } else { "s" };
            ui.label(format!("{} block{plural} found", grouped(state.found)));
        }
        if state.shared > 0 {
            let plural = if state.shared == 1 { "" } else { "s" };
            look::quiet(ui, format!("{} more block{plural} for volunteers", grouped(state.shared)));
        }
        if state.mining.is_off() {
            if self.backend.is_shared() {
                let mut shares = self.backend.shares();
                let text = "Share 1% with the volunteers who keep the network open";
                if ui.checkbox(&mut shares, text).changed()
                    && let Err(error) = self.backend.set_shares(shares)
                {
                    let title = "That did not work";
                    self.dialog = Some(Dialog::Message { title, text: error });
                }
            }
            if look::main_button(ui, "Start mining", true).clicked() {
                self.backend.start_mining();
            }
        } else if look::button(ui, "Stop mining", state.mining != Mining::Stopping).clicked() {
            self.backend.stop_mining();
        }
    }

    fn show_send(&mut self, ui: &mut Ui, state: &State, purse: &Purse) {
        look::card(ui, |ui| {
            look::heading(ui, "Send coins");
            let label = ui.label("To which address?");
            let field = TextEdit::multiline(&mut self.to).desired_rows(2).margin(vec2(10.0, 10.0));
            ui.add(field.desired_width(f32::INFINITY)).labelled_by(label.id);
            let label = ui.label("How many coins?");
            ui.horizontal_wrapped(|ui| {
                let field = TextEdit::singleline(&mut self.amount).margin(vec2(10.0, 10.0));
                ui.add_enabled(!self.everything, field.desired_width(180.0)).labelled_by(label.id);
                ui.checkbox(&mut self.everything, "Everything");
            });
            if let Some(why) = &self.send_problem {
                look::problem(ui, why);
            }
            if look::main_button(ui, "Continue", state.working.is_none()).clicked() {
                self.send_problem = self.review().err();
            }
            show_working(ui, state);
        });
        look::card(ui, |ui| {
            look::heading(ui, "Your payments");
            if purse.payments.is_empty() {
                look::quiet(ui, "None yet.");
            }
            for payment in &purse.payments {
                show_payment(ui, payment);
            }
        });
    }

    fn review(&self) -> Result<(), String> {
        // Copied addresses often come with spaces or line breaks.
        let to: String = self.to.split_whitespace().collect();
        if to.is_empty() {
            return Err("Enter the address of whoever gets the coins.".into());
        }
        let to = Address::from_text(&to, self.backend.network())
            .map_err(|error| format!("This address cannot be used: {error}."))?;
        let amount = if self.everything {
            None
        } else {
            let wrong = "Enter an amount like 12.5, with at most 8 digits after the point.";
            Some(self.amount.trim().parse().map_err(|_| wrong)?)
        };
        self.backend.send(Command::Review { to, amount });
        Ok(())
    }

    fn show_receive(&mut self, ui: &mut Ui, state: &State, purse: &Purse) {
        look::card(ui, |ui| {
            look::heading(ui, "Receive coins");
            ui.label("Give this address to whoever wants to pay you:");
            ui.label(RichText::new(&purse.address).size(18.0).family(look::bold()));
            ui.horizontal_wrapped(|ui| {
                let is_copied = self.copied.as_ref() == Some(&purse.address);
                let text = if is_copied { "Copied" } else { "Copy address" };
                if look::main_button(ui, text, !purse.address.is_empty()).clicked() {
                    ui.ctx().copy_text(purse.address.clone());
                    self.copied = Some(purse.address.clone());
                }
                if look::button(ui, "Make a new one", state.working.is_none()).clicked() {
                    self.backend.send(Command::NewAddress);
                }
            });
            show_working(ui, state);
            look::quiet(
                ui,
                "Old addresses keep working. A new one for each person makes it harder for \
                 others to see that they all belong to you.",
            );
        });
    }

    fn show_more(&mut self, ui: &mut Ui, state: &State) {
        let is_free = state.working.is_none();
        look::card(ui, |ui| {
            look::heading(ui, "Backup words");
            ui.label("Your 24 words bring all coins back if this computer breaks or gets lost.");
            if look::button(ui, "Show the words", is_free).clicked() {
                self.backend.send(Command::ShowPhrase);
            }
        });
        look::card(ui, |ui| {
            look::heading(ui, "Missing coins?");
            ui.label(
                "If you use the same words on another computer too, this one may not know about \
                 all coins.",
            );
            if look::button(ui, "Search for coins", is_free).clicked() {
                self.backend.send(Command::Search);
            }
            show_working(ui, state);
        });
        look::card(ui, |ui| {
            look::heading(ui, "Many small coins?");
            ui.label("A payment has room for a limited number of coins. This joins small ones.");
            if look::button(ui, "Join them", is_free).clicked() {
                self.backend.send(Command::Combine);
            }
        });
        if let NodeState::Running { connections, router, directory, is_public, is_ours, .. } =
            &state.node
            && self.backend.is_shared()
        {
            look::card(ui, |ui| {
                look::heading(ui, "Connections");
                ui.label(match connections {
                    0 => "Not connected to other computers yet.".into(),
                    1 => "Connected to 1 other computer.".into(),
                    count => format!("Connected to {count} other computers."),
                });
                if let Some(router) = router {
                    look::quiet(ui, format!("Your router: {router}."));
                }
                if let Some(directory) = directory {
                    look::quiet(ui, format!("Public address book: {directory}."));
                }
            });
            look::card(ui, |ui| {
                look::heading(ui, "Help new people join");
                ui.label(
                    "New nodes find the network through volunteers. A volunteer's computer takes \
                     calls from strangers, opens a port of the router at home, and is listed in a \
                     public address book.",
                );
                ui.label(
                    "Everyone can then see your internet address, so roughly where you live, and \
                     that you run 0101.",
                );
                let volunteer = self.backend.volunteer();
                let is_ready = is_free && *is_public == volunteer.is_some();
                if !is_ours {
                    look::quiet(
                        ui,
                        "This node was started in a terminal. The option \"--public yes\" does this \
                         there.",
                    );
                } else if *is_public {
                    if look::button(ui, "Stop helping", is_ready).clicked()
                        && let Err(error) = self.backend.stop_helping()
                    {
                        let title = "That did not work";
                        self.dialog = Some(Dialog::Message { title, text: error });
                    }
                } else {
                    ui.checkbox(&mut self.wants_reward, "Earn coins for it");
                    look::quiet(
                        ui,
                        "Miners share 1% with volunteers, unless they turn that off. How much you \
                         get depends on how many volunteers there are. Everyone who calls your \
                         node learns the address for it, so they can see what it earned and where \
                         those coins go.",
                    );
                    if look::button(ui, "Become a volunteer", is_ready).clicked() {
                        self.backend.send(Command::Volunteer { earns: self.wants_reward });
                    }
                }
                if *is_public {
                    look::quiet(ui, "You are a volunteer. Thank you!");
                    if volunteer.is_some_and(|volunteer| volunteer.reward.is_some()) {
                        look::quiet(ui, "What miners share with you arrives in your wallet.");
                    }
                }
            });
        }
        look::quiet(
            ui,
            format!(
                "0101 {}. Open source, without any warranty: github.com/Kshot3000/0101",
                env!("CARGO_PKG_VERSION")
            ),
        );
    }

    // Dialogs.

    fn show_dialog(&mut self, ctx: &Context, state: &State) {
        let Some(dialog) = &mut self.dialog else { return };
        let is_free = state.working.is_none();
        let frame = Frame::new().fill(look::CARD).corner_radius(8).inner_margin(Margin::same(22));
        // The command to go on with, or nothing to only close it.
        let response = Modal::new(Id::unique("dialog")).frame(frame).show(ctx, |ui| {
            ui.set_width(400.0_f32.min(ctx.content_rect().width() - 90.0));
            match dialog {
                Dialog::Password { password, was_wrong, .. } => {
                    look::heading(ui, "Your password");
                    let label = ui.label("This needs the password of the wallet.");
                    let field = TextEdit::singleline(&mut **password).password(true);
                    let field = field.desired_width(f32::INFINITY).margin(vec2(10.0, 10.0));
                    let field = ui.add(field).labelled_by(label.id);
                    let has_entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if !has_entered && ui.memory(|memory| memory.focused().is_none()) {
                        field.request_focus();
                    }
                    if *was_wrong {
                        look::problem(ui, "That was not the right password.");
                    }
                    let is_ready = is_free && !password.is_empty();
                    choose(ui, "Continue", is_ready, has_entered)
                }
                Dialog::Confirm(quote) => {
                    show_quote(ui, quote);
                    choose(ui, "Send now", is_free, false)
                }
                Dialog::Combine(possible) => {
                    look::heading(ui, "Too many small coins");
                    ui.label(format!(
                        "A payment has room for a limited number of coins, so yours can send \
                         about {} at once. Join small coins into larger ones first, then try \
                         again.",
                        in_coins(*possible)
                    ));
                    choose(ui, "Join them", is_free, false)
                }
                Dialog::Phrase(phrase) => {
                    look::heading(ui, "Your backup words");
                    ui.label("Whoever has these words can take your coins. Show them to nobody.");
                    show_phrase(ui, phrase);
                    look::main_button(ui, "Close", true).clicked().then_some(false)
                }
                Dialog::Message { title, text } => {
                    look::heading(ui, title);
                    ui.label(text.as_str());
                    look::main_button(ui, "Close", true).clicked().then_some(false)
                }
            }
        });
        let answer = response.inner.or(response.should_close().then_some(false));
        let Some(goes_on) = answer else { return };
        let dialog = self.dialog.take();
        if !goes_on {
            return;
        }
        match dialog {
            Some(Dialog::Password { then, password, .. }) => {
                self.backend.send(Command::Unlock { password, then: Box::new(then) });
            }
            Some(Dialog::Confirm(_)) => self.backend.send(Command::Pay),
            Some(Dialog::Combine(_)) => self.backend.send(Command::Combine),
            Some(Dialog::Phrase(_) | Dialog::Message { .. }) | None => {}
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}

/// Two buttons. `true` means to go on, and `false` to go back.
fn choose(ui: &mut Ui, text: &str, is_ready: bool, has_entered: bool) -> Option<bool> {
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let goes_on = look::main_button(ui, text, is_ready).clicked() || is_ready && has_entered;
        let goes_back = look::button(ui, "Cancel", true).clicked();
        if goes_on { Some(true) } else { goes_back.then_some(false) }
    })
    .inner
}

/// Says what is missing before coins can be seen, sent and mined.
fn show_progress(ui: &mut Ui, progress: Progress) {
    let (what, percent) = match progress {
        Progress::UpToDate => return,
        Progress::NoConnection => ("Looking for other computers of the network.", None),
        Progress::Headers(percent) => ("Step 1 of 2: checking the history.", Some(percent)),
        Progress::Coins(percent) => ("Step 2 of 2: fetching who owns what.", Some(percent)),
        Progress::Blocks(percent) => ("Fetching the newest blocks.", Some(percent)),
    };
    look::card(ui, |ui| {
        look::heading(ui, "Joining the network");
        ui.label(what);
        match percent {
            Some(percent) => look::progress(ui, percent),
            None => look::waiting(ui),
        }
        look::quiet(ui, "Your coins and mining have to wait until this is done.");
    });
}

fn show_working(ui: &mut Ui, state: &State) {
    if let Some(what) = &state.working {
        ui.horizontal(|ui| {
            look::waiting(ui);
            ui.label(what);
        });
    }
}

fn show_welcome(ui: &mut Ui, is_shared: bool, has_private_wallet: bool) -> Option<Setup> {
    let mut next = None;
    look::card(ui, |ui| {
        look::heading(ui, "Welcome to 0101");
        ui.label(
            "This program keeps your coins, pays with them and earns new ones with the \
             processor of your computer.",
        );
        look::quiet(
            ui,
            if is_shared {
                "This is the test network, where people try 0101 out together. Its coins have \
                 no value."
            } else {
                "For now, you try it out on a private network that exists only on this \
                 computer. Its coins have no value."
            },
        );
        if has_private_wallet {
            look::quiet(
                ui,
                "Your wallet of the private network cannot be used here, but nothing has \
                 happened to it. To open it, start this program with \"--network local\".",
            );
        }
        if look::main_button(ui, "Make a new wallet", true).clicked()
            && let Ok(secret) = new_secret()
        {
            let phrase = to_phrase(&secret);
            next = Some(Setup::Words { secret, phrase });
        }
        if look::button(ui, "I already have 24 words", true).clicked() {
            next = Some(Setup::Restore { phrase: Text::default(), problem: None });
        }
    });
    next
}

fn show_words(ui: &mut Ui, secret: &Secret, phrase: &Text) -> Option<Setup> {
    look::card(ui, |ui| {
        look::heading(ui, "Write down these 24 words");
        ui.label(
            "Use paper, and keep the order. If this computer breaks or gets lost, only these \
             words bring your coins back.",
        );
        show_phrase(ui, phrase);
        ui.label("Whoever has them can take your coins. Never photograph them, and never type them into a website.");
        back_or(ui, "I wrote them down", true, false).map(|goes_on| {
            if goes_on {
                let (secret, phrase) = (secret.clone(), phrase.clone());
                Setup::Check { secret, phrase, answers: Default::default(), problem: None }
            } else {
                Setup::Welcome
            }
        })
    })
}

fn show_phrase(ui: &mut Ui, phrase: &str) {
    let words: Vec<_> = phrase.split(' ').collect();
    let columns = if ui.available_width() > 420.0 { 3 } else { 2 };
    let rows = words.len().div_ceil(columns);
    Grid::new("words").num_columns(columns).min_row_height(24.0).spacing(vec2(26.0, 6.0)).show(
        ui,
        |ui| {
            for row in 0..rows {
                for number in (row..words.len()).step_by(rows) {
                    let word = format!("{}. {}", number + 1, words[number]);
                    ui.label(RichText::new(word).size(18.0).family(look::bold()));
                }
                ui.end_row();
            }
        },
    );
}

fn show_check(
    ui: &mut Ui,
    secret: &Secret,
    phrase: &Text,
    answers: &mut [Text; 3],
    problem: &mut Option<String>,
) -> Option<Setup> {
    look::card(ui, |ui| {
        look::heading(ui, "Check what you wrote");
        ui.label("Type in these words from your paper:");
        for (number, answer) in CHECKED.iter().zip(answers.iter_mut()) {
            let label = ui.label(format!("Word {number}"));
            let field = TextEdit::singleline(&mut **answer).margin(vec2(10.0, 10.0));
            ui.add(field.desired_width(220.0)).labelled_by(label.id);
        }
        if let Some(why) = problem {
            look::problem(ui, why.as_str());
        }
        let has_entered = ui.input(|input| input.key_pressed(Key::Enter));
        match back_or(ui, "Continue", true, has_entered)? {
            false => Some(Setup::Words { secret: secret.clone(), phrase: phrase.clone() }),
            true => {
                let words: Vec<_> = phrase.split(' ').collect();
                let is_wrong = |(number, answer): (&usize, &Text)| {
                    !answer.trim().eq_ignore_ascii_case(words[number - 1])
                };
                if let Some(wrong) = CHECKED.iter().zip(answers.iter()).position(is_wrong) {
                    *problem = Some(format!(
                        "That is not word {}. Go back and compare it with your paper.",
                        CHECKED[wrong]
                    ));
                    return None;
                }
                Some(choose_password(secret.clone(), false))
            }
        }
    })
}

fn show_restore(ui: &mut Ui, phrase: &mut Text, problem: &mut Option<String>) -> Option<Setup> {
    look::card(ui, |ui| {
        look::heading(ui, "Bring back a wallet");
        let label = ui.label("Type in your 24 words, with spaces between them:");
        let field = TextEdit::multiline(&mut **phrase).desired_rows(5).margin(vec2(10.0, 10.0));
        ui.add(field.desired_width(f32::INFINITY)).labelled_by(label.id);
        if let Some(why) = problem {
            look::problem(ui, why.as_str());
        }
        match back_or(ui, "Continue", true, false)? {
            false => Some(Setup::Welcome),
            true => match from_phrase(phrase) {
                Ok(secret) => Some(choose_password(secret, true)),
                Err(error) => {
                    *problem = Some(format!("Please check the words: {error}."));
                    None
                }
            },
        }
    })
}

fn choose_password(secret: Secret, is_old: bool) -> Setup {
    Setup::Password {
        secret,
        is_old,
        first: Text::default(),
        again: Text::default(),
        problem: None,
    }
}

/// Going on means to make the wallet.
fn show_password(
    ui: &mut Ui,
    is_old: bool,
    first: &mut Text,
    again: &mut Text,
    problem: &mut Option<String>,
    is_free: bool,
) -> Option<ControlFlow<()>> {
    look::card(ui, |ui| {
        look::heading(ui, "Choose a password");
        ui.label(
            "It protects the coins from others who use this computer. It does not replace the \
             24 words.",
        );
        for (name, text) in [("Password", &mut *first), ("The same again", &mut *again)] {
            let label = ui.label(name);
            let field = TextEdit::singleline(&mut **text).password(true).margin(vec2(10.0, 10.0));
            ui.add_enabled(is_free, field.desired_width(280.0)).labelled_by(label.id);
        }
        look::quiet(ui, "If you leave both empty, the wallet has no password.");
        if let Some(why) = problem {
            look::problem(ui, why.as_str());
        }
        let has_entered = ui.input(|input| input.key_pressed(Key::Enter));
        let text = if is_old { "Bring back the wallet" } else { "Make the wallet" };
        match back_or(ui, text, is_free, has_entered)? {
            false => Some(ControlFlow::Break(())),
            true if first != again => {
                *problem = Some("The two passwords are not the same.".into());
                None
            }
            true => {
                *problem = None;
                Some(ControlFlow::Continue(()))
            }
        }
    })
}

/// Two buttons. `true` means to go on, and `false` to go back.
fn back_or(ui: &mut Ui, text: &str, is_free: bool, has_entered: bool) -> Option<bool> {
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        let goes_on = look::main_button(ui, text, is_free).clicked() || is_free && has_entered;
        let goes_back = look::button(ui, "Back", is_free).clicked();
        if goes_on { Some(true) } else { goes_back.then_some(false) }
    })
    .inner
}

fn show_quote(ui: &mut Ui, quote: &Quote) {
    look::heading(ui, if quote.is_combination { "Join small coins?" } else { "Send this?" });
    Grid::new("quote").num_columns(2).min_row_height(24.0).spacing(vec2(20.0, 6.0)).show(
        ui,
        |ui| {
            for (name, amount) in [("Amount", quote.amount), ("Fee", quote.fee)] {
                ui.label(name);
                ui.label(RichText::new(format!("{} coins", in_coins(amount))).family(look::bold()));
                ui.end_row();
            }
        },
    );
    ui.label(if quote.is_combination { "To your own address" } else { "To" });
    ui.label(RichText::new(&quote.to).family(look::bold()));
    if !quote.is_combination {
        look::quiet(ui, "Compare the address. A payment cannot be taken back.");
    }
}

fn show_payment(ui: &mut Ui, payment: &Payment) {
    ui.separator();
    let progress = match payment.stage {
        Stage::Waiting => "Waiting to be mined",
        Stage::Done => "Done",
        Stage::Failed => "Failed, its coins are gone",
        Stage::InDoubt => {
            "Its coins are gone, but may come back. Wait a few minutes before you pay again"
        }
    };
    let coins = format!("{} coins", in_coins(payment.amount));
    ui.label(RichText::new(coins).size(18.0).family(look::bold()));
    ui.label(format!("{progress}, {}", age(payment.time_ms)));
    look::quiet(ui, format!("To {}", payment.to));
}

/// Leaves out zeros at the end and puts commas between thousands.
fn in_coins(amount: Amount) -> String {
    let text = amount.to_string();
    let (coins, rest) = text.split_once('.').unwrap_or((&text, ""));
    let rest = rest.trim_end_matches('0');
    let point = if rest.is_empty() { "" } else { "." };
    format!("{}{point}{rest}", grouped(coins.parse().unwrap_or(0)))
}

fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn age(time_ms: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let minutes = now.saturating_sub(time_ms) / 60_000;
    let (count, unit) = match minutes {
        0 => return "less than a minute ago".into(),
        1..60 => (minutes, "minute"),
        60..1_440 => (minutes / 60, "hour"),
        _ => (minutes / 1_440, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_easy_to_read() {
        assert_eq!([0, 999, 1_000, 1_234_567].map(grouped), ["0", "999", "1,000", "1,234,567"]);
        let coins = |units| in_coins(Amount::from_units(units).unwrap());
        assert_eq!(coins(0), "0");
        assert_eq!(coins(150_000), "0.0015");
        assert_eq!(coins(4_132_800_000_000), "41,328");
        assert_eq!(coins(100_000_000_001), "1,000.00000001");
    }

    #[test]
    fn times_are_easy_to_read() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        let ages = [0, 61, 7_300, 90_000].map(|seconds| age(now - seconds * 1_000));
        assert_eq!(ages, ["less than a minute ago", "1 minute ago", "2 hours ago", "1 day ago"]);
    }
}
