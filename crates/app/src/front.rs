//! What comes before everything else: which network to be part of.

use std::path::{Path, PathBuf};

use eframe::egui::{CentralPanel, Context, Frame, Margin, Panel, ScrollArea, TextEdit, Ui, vec2};
use zero1_core::network::Network;
use zero1_node::{InvitationError, Membership};

use crate::{App, backend::Backend, look};

/// Starts everything for a network.
type Open = Box<dyn Fn(Network, &Context) -> Backend>;

/// The whole window. It asks for a network only once, and only if there is none for
/// everyone yet.
pub struct Front {
    /// Where the node of the test network keeps its files.
    node_folder: PathBuf,
    open: Open,
    app: Option<App>,
    invitation: String,
    problem: Option<String>,
}

impl Front {
    /// Without a `network`, people choose. [`look::set_up`] has to be called before.
    pub fn new(
        node_folder: &Path,
        network: Option<Network>,
        ctx: &Context,
        open: impl Fn(Network, &Context) -> Backend + 'static,
    ) -> Self {
        let app = network.map(|network| App::new(open(network, ctx)));
        let (node_folder, open) = (node_folder.to_owned(), Box::new(open));
        Self { node_folder, open, app, invitation: String::new(), problem: None }
    }

    pub fn app(&self) -> Option<&App> {
        self.app.as_ref()
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if let Some(app) = &mut self.app {
            return app.show(ui);
        }
        let margin = Margin { left: 20, right: 20, top: 18, bottom: 12 };
        let frame = Frame::new().fill(look::PLUM).inner_margin(margin);
        Panel::top("top").frame(frame).show_separator_line(false).show(ui, |ui| {
            look::sign(ui, false);
        });
        let frame = Frame::new().fill(look::PEACH).inner_margin(Margin::same(20));
        let chosen = CentralPanel::default().frame(frame).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.choose(ui)).inner
        });
        if let Some(network) = chosen.inner {
            self.app = Some(App::new((self.open)(network, ui.ctx())));
        }
    }

    fn choose(&mut self, ui: &mut Ui) -> Option<Network> {
        let mut chosen = None;
        look::card(ui, |ui| {
            look::heading(ui, "Join a network");
            let label = ui.label("Paste the invitation that you got from someone in it:");
            let field = TextEdit::singleline(&mut self.invitation).margin(vec2(10.0, 10.0));
            let field = field.hint_text("0101-").desired_width(f32::INFINITY);
            ui.add(field).labelled_by(label.id);
            if let Some(why) = &self.problem {
                look::problem(ui, format!("That did not work: {why}."));
            }
            if look::main_button(ui, "Join", true).clicked() {
                let invitation = self.invitation.parse();
                let join = |invitation| Membership::join(&self.node_folder, invitation);
                chosen = self.note(invitation.and_then(join));
            }
        });
        look::card(ui, |ui| {
            look::heading(ui, "Start a new network");
            ui.label(
                "This computer becomes its first node. You get an invitation to send to others.",
            );
            if look::button(ui, "Start a network", true).clicked() {
                chosen = self.note(Membership::start(&self.node_folder));
            }
        });
        look::card(ui, |ui| {
            look::heading(ui, "Only look around");
            ui.label("Try everything out on a private network that exists only on this computer.");
            if look::button(ui, "Try it alone", true).clicked() {
                chosen = Some(Network::Local);
            }
        });
        look::quiet(ui, "All of these are for testing. Their coins have no value.");
        chosen
    }

    fn note(&mut self, result: Result<Membership, InvitationError>) -> Option<Network> {
        let result = result.and_then(|membership| membership.save(&self.node_folder));
        self.problem = result.as_ref().err().map(ToString::to_string);
        result.is_ok().then_some(Network::Test)
    }
}

impl eframe::App for Front {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }
}
