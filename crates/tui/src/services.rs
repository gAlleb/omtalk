//! The services window: what a server offers and its commands, as Gajim's "Discover
//! Services" and "Execute Command". A model only; the view draws it, the runtime asks the
//! server.

use crossterm::event::{KeyCode, KeyEvent};
use omtalk_xmpp::services::{CommandAction, CommandStatus, CommandStep, Note, ServiceInfo, ServiceItem};
use omtalk_xmpp::{BareJid, Jid};
use xmpp_parsers::data_forms::{DataForm, DataFormType, FieldType};

/// What the window asks the runtime to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Room {
        token: String,
        account: BareJid,
        room: BareJid,
        node: String,
        form: Option<DataForm>,
    },
    Browse {
        token: String,
        account: BareJid,
        jid: Jid,
        node: Option<String>,
    },
    Execute {
        token: String,
        account: BareJid,
        jid: Jid,
        node: String,
        session: Option<String>,
        action: CommandAction,
        form: Option<DataForm>,
    },
}

/// One address (or node) as the server described it.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub info: Option<ServiceInfo>,
    pub items: Vec<ServiceItem>,
    pub commands: Vec<ServiceItem>,
}

#[derive(Debug, Clone)]
pub struct FieldState {
    pub var: Option<String>,
    pub label: String,
    pub kind: FieldType,
    pub required: bool,
    pub desc: Option<String>,
    /// Text being edited, or the chosen option's value.
    pub value: String,
    /// For list-multi: the chosen values.
    pub chosen: Vec<String>,
    /// (label, value)
    pub options: Vec<(String, String)>,
    /// Option under the cursor, for lists.
    pub option_cursor: usize,
}

impl FieldState {
    pub fn editable(&self) -> bool {
        !matches!(self.kind, FieldType::Fixed | FieldType::Hidden)
    }

    pub fn shown(&self) -> bool {
        self.kind != FieldType::Hidden
    }
}

#[derive(Debug, Clone)]
pub struct FormState {
    pub jid: Jid,
    pub step: CommandStep,
    /// The command's title as listed.
    pub title: String,
    pub fields: Vec<FieldState>,
    /// Which field has the cursor, among the editable ones' indexes.
    pub focus: usize,
    /// A button has the cursor instead (Tab past the last field): its place among the
    /// step's actions, then Cancel.
    pub button: Option<usize>,
    /// How far a result (a long table, say) is scrolled down, in rows.
    pub scroll: usize,
}

impl FormState {
    /// The buttons of a running step, in their order: its actions, then Cancel.
    pub fn buttons(&self) -> Vec<CommandAction> {
        let mut buttons = self.step.actions.clone();
        buttons.push(CommandAction::Cancel);
        buttons
    }

    pub fn finished(&self) -> bool {
        self.step.status != CommandStatus::Executing
    }

    pub fn notes(&self) -> &[Note] {
        &self.step.notes
    }
}

pub struct Services {
    pub room: bool,
    /// The command endpoint can differ from the address being browsed.
    pending: Option<(String, Jid)>,
    pub room_target: Option<BareJid>,
    pub room_nick: Option<String>,
    pub account: BareJid,
    pub jid: Jid,
    pub node: Option<String>,
    pub listing: Option<Listing>,
    /// Row under the cursor: items first, then commands.
    pub cursor: usize,
    /// A button of the listing has the cursor instead (Tab): Back, Reload, Close.
    pub button: Option<usize>,
    /// Where Back goes.
    back: Vec<(Jid, Option<String>)>,
    pub form: Option<FormState>,
    /// A failure to show, in words.
    pub problem: Option<String>,
    pub loading: bool,
}

/// The buttons below a listing: Back, Reload, Close.
pub const LISTING_BUTTONS: usize = 3;

impl Services {
    pub fn open(account: BareJid, jid: Jid) -> (Self, Request) {
        let token = omtalk_xmpp::receipts::new_id();
        let request = Request::Browse {
            token: token.clone(),
            account: account.clone(),
            jid: jid.clone(),
            node: None,
        };
        let services = Self {
            room: false,
            pending: Some((token, jid.clone())),
            room_target: None,
            room_nick: None,
            account,
            jid,
            node: None,
            listing: None,
            cursor: 0,
            button: None,
            back: Vec::new(),
            form: None,
            problem: None,
            loading: true,
        };
        (services, request)
    }

    pub fn room(account: BareJid, room: BareJid) -> Self {
        let (mut services, _) = Self::open(account, room.clone().into());
        services.room = true;
        services.pending = None;
        services.listing = Some(crate::room_admin::listing(&room));
        services.loading = false;
        services
    }

    pub fn accepts(&self, token: &str, account: &BareJid, jid: &Jid) -> bool {
        self.loading
            && &self.account == account
            && self
                .pending
                .as_ref()
                .is_some_and(|(id, target)| id == token && target == jid)
    }

    /// Where "back" leads from the first place: for a biboumi channel, its IRC server,
    /// whose commands set the connection (port, TLS, password, nick).
    pub fn with_parent(mut self, parent: Jid) -> Self {
        self.back.push((parent, None));
        self
    }

    pub fn rows(&self) -> usize {
        self.listing
            .as_ref()
            .map(|l| l.items.len() + l.commands.len())
            .unwrap_or(0)
    }

    pub fn listed(&mut self, jid: &Jid, node: &Option<String>, listing: Result<Listing, String>) {
        if &self.jid != jid || &self.node != node {
            return; // an answer for a place we have left
        }
        self.pending = None;
        self.loading = false;
        match listing {
            Ok(listing) => {
                self.listing = Some(listing);
                self.problem = None;
            }
            Err(problem) => self.problem = Some(problem),
        }
        self.cursor = self.cursor.min(self.rows().saturating_sub(1));
    }

    /// The answer to a command step.
    pub fn stepped(&mut self, jid: Jid, title: String, step: Result<CommandStep, String>) {
        self.pending = None;
        self.loading = false;
        match step {
            Ok(step) => {
                let fields = step.form.as_ref().map(fields_of).unwrap_or_default();
                let focus = fields.iter().position(FieldState::editable).unwrap_or(0);
                self.form = Some(FormState {
                    jid,
                    step,
                    title,
                    fields,
                    focus,
                    button: None,
                    scroll: 0,
                });
                self.problem = None;
            }
            Err(problem) => self.problem = Some(problem),
        }
    }

    /// `None` keeps the window open; `Some(request)` asks the runtime.
    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if self.form.is_some() {
            return self.form_key(key);
        }
        // Tab goes to the buttons below the list and through them; ←/→ there too,
        // Enter presses the one picked, ↑/↓ go back to the list.
        if let Some(button) = self.button {
            return match key.code {
                KeyCode::Esc => Outcome::Close,
                KeyCode::Left => {
                    self.button = Some(button.saturating_sub(1));
                    Outcome::Stay
                }
                KeyCode::Right => {
                    self.button = Some((button + 1).min(LISTING_BUTTONS - 1));
                    Outcome::Stay
                }
                KeyCode::Tab => {
                    self.button = (button + 1 < LISTING_BUTTONS).then_some(button + 1);
                    Outcome::Stay
                }
                KeyCode::BackTab => {
                    self.button = button.checked_sub(1);
                    Outcome::Stay
                }
                KeyCode::Up | KeyCode::Down => {
                    self.button = None;
                    Outcome::Stay
                }
                KeyCode::Enter => {
                    self.button = None;
                    match button {
                        0 => self.go_back(),
                        1 => self.reload(),
                        _ => Outcome::Close,
                    }
                }
                _ => Outcome::Stay,
            };
        }
        match key.code {
            KeyCode::Esc => Outcome::Close,
            KeyCode::Tab => {
                self.button = Some(0);
                Outcome::Stay
            }
            KeyCode::BackTab => {
                self.button = Some(LISTING_BUTTONS - 1);
                Outcome::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.cursor = self.cursor.saturating_sub(1);
                Outcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(self.rows().saturating_sub(1));
                Outcome::Stay
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.enter(),
            KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => self.go_back(),
            KeyCode::Char('r') => self.reload(),
            _ => Outcome::Stay,
        }
    }

    /// Opens the row under the cursor: an address or node is browsed, a command run.
    pub fn enter(&mut self) -> Outcome {
        if self.loading {
            return Outcome::Stay;
        }
        let Some(listing) = &self.listing else {
            return Outcome::Stay;
        };
        if self.cursor < listing.items.len() {
            let item = listing.items[self.cursor].clone();
            self.back.push((self.jid.clone(), self.node.clone()));
            self.jid = item.jid;
            self.node = item.node;
            self.listing = None;
            self.cursor = 0;
            return self.reload();
        }
        let Some(command) = listing.commands.get(self.cursor - listing.items.len()).cloned() else {
            return Outcome::Stay;
        };
        let Some(node) = command.node.clone() else {
            return Outcome::Stay;
        };
        if self.room {
            let token = omtalk_xmpp::receipts::new_id();
            self.pending = Some((token.clone(), self.jid.clone()));
            self.node = Some(node.clone());
            self.loading = true;
            self.problem = None;
            return Outcome::Request(
                Request::Room {
                    token,
                    account: self.account.clone(),
                    room: self.jid.to_bare(),
                    node,
                    form: None,
                },
                command.name.unwrap_or_default(),
            );
        }
        self.loading = true;
        let token = omtalk_xmpp::receipts::new_id();
        self.pending = Some((token.clone(), command.jid.clone()));
        Outcome::Request(
            Request::Execute {
                token,
                account: self.account.clone(),
                jid: command.jid.clone(),
                node,
                session: None,
                action: CommandAction::Execute,
                form: None,
            },
            command.name.unwrap_or_default(),
        )
    }

    pub fn go_back(&mut self) -> Outcome {
        match self.back.pop() {
            Some((jid, node)) => {
                self.jid = jid;
                self.node = node;
                self.listing = None;
                self.cursor = 0;
                self.reload()
            }
            None => Outcome::Stay,
        }
    }

    pub fn reload(&mut self) -> Outcome {
        if self.room {
            self.pending = None;
            self.node = None;
            self.form = None;
            self.problem = None;
            self.loading = false;
            self.listing = Some(crate::room_admin::listing(&self.jid.to_bare()));
            return Outcome::Stay;
        }
        self.loading = true;
        self.problem = None;
        let token = omtalk_xmpp::receipts::new_id();
        self.pending = Some((token.clone(), self.jid.clone()));
        Outcome::Request(
            Request::Browse {
                token,
                account: self.account.clone(),
                jid: self.jid.clone(),
                node: self.node.clone(),
            },
            String::new(),
        )
    }

    /// A click on a listed row: the same as moving there and pressing Enter.
    pub fn click_row(&mut self, row: usize) -> Outcome {
        self.cursor = row.min(self.rows().saturating_sub(1));
        self.enter()
    }

    /// A click on a form field: it takes the cursor; a switch or a choice also turns.
    /// A click on a field's row: focus, a switch or a choice changes, and in a
    /// many-choice list the option on that row is ticked or unticked.
    pub fn click_field(&mut self, index: usize, option: Option<usize>) -> Outcome {
        if let Some(form) = self.form.as_mut().filter(|f| !f.finished())
            && let Some(field) = form.fields.get_mut(index).filter(|f| f.editable())
        {
            form.focus = index;
            match (&field.kind, option) {
                (FieldType::Boolean | FieldType::ListSingle, _) => edit(field, KeyCode::Char(' ')),
                (FieldType::ListMulti, Some(option)) => {
                    field.option_cursor = option;
                    edit(field, KeyCode::Char(' '));
                }
                _ => {}
            }
        }
        Outcome::Stay
    }

    fn form_key(&mut self, key: KeyEvent) -> Outcome {
        let form = self.form.as_mut().expect("checked");
        if form.finished() {
            // A result: scrolled through, and any of Esc, Enter, Backspace leaves it for
            // the listing.
            match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace => self.form = None,
                KeyCode::Up | KeyCode::Char('k') => form.scroll = form.scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => form.scroll += 1,
                KeyCode::PageUp => form.scroll = form.scroll.saturating_sub(10),
                KeyCode::PageDown => form.scroll += 10,
                KeyCode::Home => form.scroll = 0,
                _ => {}
            }
            return Outcome::Stay;
        }
        let editable: Vec<usize> = form
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| f.editable())
            .map(|(i, _)| i)
            .collect();
        let position = editable.iter().position(|&i| i == form.focus).unwrap_or(0);
        let buttons = form.buttons();
        // Tab goes through the fields, then the buttons, then round again.
        match (key.code, form.button) {
            (KeyCode::Esc, _) => return self.act(CommandAction::Cancel),
            (KeyCode::Enter, Some(button)) => {
                let action = buttons.get(button).copied().unwrap_or(CommandAction::Cancel);
                return self.act(action);
            }
            (KeyCode::Enter, None) => {
                let action = form.step.default_action.unwrap_or(CommandAction::Complete);
                return self.act(action);
            }
            (KeyCode::Left, Some(button)) => form.button = Some(button.saturating_sub(1)),
            (KeyCode::Right, Some(button)) => form.button = Some((button + 1).min(buttons.len() - 1)),
            (KeyCode::Tab, Some(button)) if button + 1 < buttons.len() => form.button = Some(button + 1),
            (KeyCode::Tab, Some(_)) => {
                form.button = None;
                if let Some(&first) = editable.first() {
                    form.focus = first;
                } else {
                    form.button = Some(0);
                }
            }
            (KeyCode::BackTab, Some(0)) | (KeyCode::Up, Some(_)) => {
                form.button = None;
                if let Some(&last) = editable.last() {
                    form.focus = last;
                }
            }
            (KeyCode::BackTab, Some(button)) => form.button = Some(button - 1),
            (KeyCode::Tab, None) if editable.is_empty() || position + 1 == editable.len() => {
                // The default one first, as Enter would press it.
                let default = form.step.default_action.unwrap_or(CommandAction::Complete);
                form.button = Some(buttons.iter().position(|&b| b == default).unwrap_or(0));
            }
            (KeyCode::BackTab, None) if editable.is_empty() || position == 0 => {
                form.button = Some(buttons.len() - 1);
            }
            (KeyCode::Tab | KeyCode::Down, None) if !editable.is_empty() => {
                form.focus = editable[(position + 1) % editable.len()];
            }
            (KeyCode::BackTab | KeyCode::Up, None) if !editable.is_empty() => {
                form.focus = editable[(position + editable.len() - 1) % editable.len()];
            }
            (_, Some(_)) => {}
            (code, None) => {
                if let Some(field) = form.fields.get_mut(form.focus) {
                    edit(field, code);
                }
            }
        }
        Outcome::Stay
    }

    /// A step on the open form: its values go with it, except when cancelling.
    pub fn act(&mut self, action: CommandAction) -> Outcome {
        if self.loading && action != CommandAction::Cancel {
            return Outcome::Stay;
        }
        let Some(form) = &self.form else {
            return Outcome::Stay;
        };
        let filled = (action != CommandAction::Cancel).then(|| submission(form));
        if self.room {
            if action == CommandAction::Cancel {
                self.pending = None;
                self.form = None;
                self.node = None;
                self.loading = false;
                self.problem = None;
                return Outcome::Stay;
            }
            let node = form.step.node.clone();
            let title = form.title.clone();
            let token = omtalk_xmpp::receipts::new_id();
            self.pending = Some((token.clone(), self.jid.clone()));
            self.loading = true;
            return Outcome::Request(
                Request::Room {
                    token,
                    account: self.account.clone(),
                    room: self.jid.to_bare(),
                    node,
                    form: filled,
                },
                title,
            );
        }
        let token = omtalk_xmpp::receipts::new_id();
        let request = Request::Execute {
            token: token.clone(),
            account: self.account.clone(),
            jid: form.jid.clone(),
            node: form.step.node.clone(),
            session: form.step.session.clone(),
            action,
            form: filled,
        };
        let title = form.title.clone();
        if action == CommandAction::Cancel {
            self.form = None;
            self.pending = None;
            self.loading = false;
        } else {
            self.pending = Some((token, form.jid.clone()));
            self.loading = true;
        }
        Outcome::Request(request, title)
    }
}

/// What a key did to the window.
#[derive(Debug, Clone, PartialEq)]
// Lives for one key press; boxing would only add noise.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    Stay,
    Close,
    /// Ask the server; the text is the command's title, for the form.
    Request(Request, String),
}

fn edit(field: &mut FieldState, code: KeyCode) {
    match field.kind {
        FieldType::Boolean => {
            if matches!(code, KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right) {
                let on = matches!(field.value.as_str(), "1" | "true");
                field.value = if on { "0" } else { "1" }.into();
            }
        }
        FieldType::ListSingle => {
            let len = field.options.len();
            if len == 0 {
                return;
            }
            let step = match code {
                KeyCode::Left => len - 1,
                KeyCode::Right | KeyCode::Char(' ') => 1,
                _ => return,
            };
            field.option_cursor = (field.option_cursor + step) % len;
            field.value = field.options[field.option_cursor].1.clone();
        }
        FieldType::ListMulti => {
            let len = field.options.len();
            if len == 0 {
                return;
            }
            match code {
                KeyCode::Left => field.option_cursor = (field.option_cursor + len - 1) % len,
                KeyCode::Right => field.option_cursor = (field.option_cursor + 1) % len,
                KeyCode::Char(' ') => {
                    let value = field.options[field.option_cursor].1.clone();
                    match field.chosen.iter().position(|v| v == &value) {
                        Some(at) => drop(field.chosen.remove(at)),
                        None => field.chosen.push(value),
                    }
                }
                _ => {}
            }
        }
        _ => match code {
            KeyCode::Char(c) => field.value.push(c),
            KeyCode::Backspace => drop(field.value.pop()),
            _ => {}
        },
    }
}

fn fields_of(form: &DataForm) -> Vec<FieldState> {
    form.fields
        .iter()
        .map(|f| {
            let options: Vec<(String, String)> = f
                .options
                .iter()
                .map(|o| {
                    (
                        o.label.clone().unwrap_or_else(|| o.value.clone()),
                        o.value.clone(),
                    )
                })
                .collect();
            let value = match f.type_ {
                FieldType::ListMulti | FieldType::JidMulti | FieldType::TextMulti => {
                    f.values.join(if f.type_ == FieldType::TextMulti {
                        "\n"
                    } else {
                        ", "
                    })
                }
                _ => f.values.first().cloned().unwrap_or_default(),
            };
            let option_cursor = options.iter().position(|(_, v)| v == &value).unwrap_or(0);
            FieldState {
                var: f.var.clone(),
                label: f.label.clone().or_else(|| f.var.clone()).unwrap_or_default(),
                kind: f.type_.clone(),
                required: f.required,
                desc: f.desc.clone(),
                value,
                chosen: if f.type_ == FieldType::ListMulti {
                    f.values.clone()
                } else {
                    Vec::new()
                },
                options,
                option_cursor,
            }
        })
        .collect()
}

/// The server's own form with our values put in: hidden fields (FORM_TYPE and the
/// like) go back untouched, as XEP-0004 asks.
fn submission(form: &FormState) -> DataForm {
    let mut out = form.step.form.clone().unwrap_or(DataForm {
        type_: DataFormType::Submit,
        title: None,
        instructions: None,
        fields: Vec::new(),
    });
    out.type_ = DataFormType::Submit;
    out.title = None;
    out.instructions = None;
    for field in &mut out.fields {
        let Some(state) = form.fields.iter().find(|s| s.var == field.var && s.var.is_some()) else {
            continue;
        };
        field.values = match state.kind {
            FieldType::Hidden | FieldType::Fixed => continue,
            FieldType::ListMulti => state.chosen.clone(),
            FieldType::JidMulti => state
                .value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(Into::into)
                .collect(),
            FieldType::TextMulti => state.value.lines().map(Into::into).collect(),
            _ if state.value.is_empty() => Vec::new(),
            _ => vec![state.value.clone()],
        };
        field.options.clear();
        field.label = None;
        field.desc = None;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use omtalk_xmpp::Element;

    #[test]
    fn room_forms_use_muc_requests_preserve_server_fields_and_cancel_locally() {
        let account = "me@example.org".parse().unwrap();
        let room: BareJid = "room@muc.example.org".parse().unwrap();
        let mut services = Services::room(account, room.clone());
        let Outcome::Request(
            Request::Room {
                node,
                token,
                form: None,
                ..
            },
            _,
        ) = services.enter()
        else {
            panic!("room config request")
        };
        assert_eq!(node, "config");
        let mut step = step(Some(form()), CommandStatus::Executing);
        step.node = "config".into();
        step.actions = vec![CommandAction::Complete];
        services.stepped(room.into(), "Configuration".into(), Ok(step));
        services.loading = false;
        let Outcome::Request(
            Request::Room {
                form: Some(sent),
                token: next,
                ..
            },
            _,
        ) = services.act(CommandAction::Complete)
        else {
            panic!("room config submission")
        };
        assert_ne!(token, next, "a new operation cannot accept a stale answer");
        assert_eq!(sent.type_, DataFormType::Submit);
        assert_eq!(
            sent.fields
                .iter()
                .find(|f| f.var.as_deref() == Some("FORM_TYPE"))
                .unwrap()
                .values,
            ["http://jabber.org/protocol/admin"]
        );
        assert!(
            matches!(services.act(CommandAction::Complete), Outcome::Stay),
            "no double submit while waiting"
        );
        assert!(matches!(services.act(CommandAction::Cancel), Outcome::Stay));
        assert!(services.pending.is_none() && services.form.is_none());
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn form() -> DataForm {
        let element: Element = r#"<x xmlns="jabber:x:data" type="form">
            <title>Add user</title>
            <field var="FORM_TYPE" type="hidden"><value>http://jabber.org/protocol/admin</value></field>
            <field var="accountjid" type="jid-single" label="Account"/>
            <field var="password" type="text-private" label="Password"/>
            <field var="notify" type="boolean" label="Notify"><value>0</value></field>
            <field var="role" type="list-single" label="Role"><value>user</value>
              <option label="User"><value>user</value></option><option label="Admin"><value>admin</value></option></field>
            <field type="fixed"><value>Read this first</value></field>
        </x>"#
            .parse()
            .unwrap();
        DataForm::try_from(element).unwrap()
    }

    fn step(form: Option<DataForm>, status: CommandStatus) -> CommandStep {
        CommandStep {
            node: "add-user".into(),
            session: Some("s1".into()),
            status,
            form,
            notes: Vec::new(),
            table: None,
            actions: vec![CommandAction::Complete],
            default_action: Some(CommandAction::Complete),
        }
    }

    fn services() -> Services {
        let (mut services, _) = Services::open(
            "admin@example.org".parse().unwrap(),
            "example.org".parse().unwrap(),
        );
        services.listed(
            &"example.org".parse().unwrap(),
            &None,
            Ok(Listing {
                info: None,
                items: vec![ServiceItem {
                    jid: "muc.example.org".parse().unwrap(),
                    node: None,
                    name: Some("Rooms".into()),
                }],
                commands: vec![ServiceItem {
                    jid: "example.org".parse().unwrap(),
                    node: Some("add-user".into()),
                    name: Some("Add user".into()),
                }],
            }),
        );
        services
    }

    #[test]
    fn tab_reaches_the_listings_buttons_and_enter_presses_the_one_picked() {
        let mut services = Services::open(
            "me@example.org".parse().unwrap(),
            "irc.example.org".parse().unwrap(),
        )
        .0;
        services.on_key(key(KeyCode::Tab));
        assert_eq!(services.button, Some(0), "Back first");
        services.on_key(key(KeyCode::Right));
        assert_eq!(services.button, Some(1));
        assert!(
            matches!(
                services.on_key(key(KeyCode::Enter)),
                Outcome::Request(Request::Browse { .. }, _)
            ),
            "Reload"
        );
        assert_eq!(services.button, None, "back to the list");
        for _ in 0..LISTING_BUTTONS {
            services.on_key(key(KeyCode::Tab));
        }
        assert_eq!(services.button, Some(LISTING_BUTTONS - 1), "Close");
        assert_eq!(services.on_key(key(KeyCode::Enter)), Outcome::Close);
        services.on_key(key(KeyCode::Tab));
        services.on_key(key(KeyCode::Down));
        assert_eq!(services.button, None, "↓ goes back to the rows");
    }

    #[test]
    fn tab_goes_past_the_fields_to_the_buttons_and_enter_presses_the_one_reached() {
        use omtalk_xmpp::services::{CommandAction, CommandStatus, CommandStep};
        let mut services = Services::open(
            "me@example.org".parse().unwrap(),
            "irc.example.org".parse().unwrap(),
        )
        .0;
        let step = CommandStep {
            node: "configure".into(),
            session: Some("s1".into()),
            status: CommandStatus::Executing,
            actions: vec![CommandAction::Complete],
            default_action: Some(CommandAction::Complete),
            form: None,
            notes: Vec::new(),
            table: None,
        };
        services.form = Some(FormState {
            jid: "irc.example.org".parse().unwrap(),
            step,
            title: "Configure".into(),
            fields: Vec::new(),
            focus: 0,
            button: None,
            scroll: 0,
        });
        // No field: Tab goes to the buttons, Done first; → Cancel; Enter presses it.
        services.on_key(key(KeyCode::Tab));
        assert_eq!(services.form.as_ref().unwrap().button, Some(0));
        services.on_key(key(KeyCode::Right));
        assert_eq!(services.form.as_ref().unwrap().button, Some(1));
        match services.on_key(key(KeyCode::Enter)) {
            Outcome::Request(Request::Execute { action, .. }, _) => assert_eq!(action, CommandAction::Cancel),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn browsing_goes_into_items_and_back() {
        let mut services = services();
        let outcome = services.on_key(key(KeyCode::Enter));
        assert!(
            matches!(outcome, Outcome::Request(Request::Browse { ref jid, .. }, _) if jid.as_str() == "muc.example.org")
        );
        assert_eq!(services.jid.as_str(), "muc.example.org");
        let back = services.on_key(key(KeyCode::Backspace));
        assert!(
            matches!(back, Outcome::Request(Request::Browse { ref jid, .. }, _) if jid.as_str() == "example.org")
        );
        assert_eq!(services.on_key(key(KeyCode::Esc)), Outcome::Close);
    }

    #[test]
    fn paste_into_a_form_skips_hidden_fields_without_shifting_the_target() {
        let mut service = services();
        service.stepped(
            "example.org".parse().unwrap(),
            "Add user".into(),
            Ok(step(Some(form()), CommandStatus::Executing)),
        );
        let mut app = crate::app::App::new(
            vec![service.account.clone()],
            crate::config::Modifier::Ctrl,
            26,
            30,
        );
        app.services = Some(service);
        app.on_paste("first@example.org");
        app.on_key(key(KeyCode::Tab));
        app.on_paste("second");
        app.on_key(key(KeyCode::Tab));
        app.on_paste(" ");
        let fields = &app.services.as_ref().unwrap().form.as_ref().unwrap().fields;
        assert_eq!(
            fields.iter().find(|f| f.label == "Account").unwrap().value,
            "first@example.org"
        );
        assert_eq!(
            fields.iter().find(|f| f.label == "Password").unwrap().value,
            "second"
        );
        assert_eq!(fields.iter().find(|f| f.label == "Notify").unwrap().value, "0");
        assert!(app.input.is_empty());
    }

    #[test]
    fn a_command_runs_and_its_form_goes_back_filled() {
        let mut services = services();
        services.on_key(key(KeyCode::Down));
        let run = services.on_key(key(KeyCode::Enter));
        assert!(
            matches!(run, Outcome::Request(Request::Execute { action: CommandAction::Execute, session: None, .. }, ref title) if title == "Add user")
        );

        services.stepped(
            "example.org".parse().unwrap(),
            "Add user".into(),
            Ok(step(Some(form()), CommandStatus::Executing)),
        );
        // The cursor starts on the first field one can edit, skipping hidden ones.
        assert_eq!(
            services.form.as_ref().unwrap().fields[services.form.as_ref().unwrap().focus].label,
            "Account"
        );
        for c in "new@example.org".chars() {
            services.on_key(key(KeyCode::Char(c)));
        }
        services.on_key(key(KeyCode::Tab));
        for c in "секрет".chars() {
            services.on_key(key(KeyCode::Char(c)));
        }
        services.on_key(key(KeyCode::Tab));
        services.on_key(key(KeyCode::Char(' '))); // notify on
        services.on_key(key(KeyCode::Tab));
        services.on_key(key(KeyCode::Right)); // role: admin

        let Outcome::Request(
            Request::Execute {
                action,
                session,
                form: Some(sent),
                ..
            },
            _,
        ) = services.on_key(key(KeyCode::Enter))
        else {
            panic!("Enter submits")
        };
        assert_eq!(
            (action, session.as_deref()),
            (CommandAction::Complete, Some("s1"))
        );
        assert_eq!(sent.type_, DataFormType::Submit);
        let value = |var: &str| {
            sent.fields
                .iter()
                .find(|f| f.var.as_deref() == Some(var))
                .unwrap()
                .values
                .clone()
        };
        assert_eq!(
            value("FORM_TYPE"),
            ["http://jabber.org/protocol/admin"],
            "hidden fields go back untouched"
        );
        assert_eq!(value("accountjid"), ["new@example.org"]);
        assert_eq!(value("password"), ["секрет"]);
        assert_eq!(value("notify"), ["1"]);
        assert_eq!(value("role"), ["admin"]);
    }

    #[test]
    fn only_the_current_command_endpoint_can_answer_and_cancel_invalidates_it() {
        let mut services = services();
        let endpoint: Jid = "commands.example.org".parse().unwrap();
        services.listing.as_mut().unwrap().commands[0].jid = endpoint.clone();
        services.cursor = 1;
        let Outcome::Request(Request::Execute { token, .. }, _) = services.enter() else {
            panic!("run the selected command")
        };
        assert!(services.accepts(&token, &services.account, &endpoint));
        assert!(!services.accepts(&token, &services.account, &services.jid));
        assert_eq!(services.enter(), Outcome::Stay);
        services.stepped(
            endpoint.clone(),
            "Add user".into(),
            Ok(step(Some(form()), CommandStatus::Executing)),
        );
        let Outcome::Request(Request::Execute { token: next, .. }, _) = services.act(CommandAction::Complete)
        else {
            panic!("submit the requested form")
        };
        assert!(!services.accepts(&token, &services.account, &endpoint));
        assert!(services.accepts(&next, &services.account, &endpoint));
        assert_eq!(services.act(CommandAction::Complete), Outcome::Stay);
        services.act(CommandAction::Cancel);
        assert!(!services.accepts(&next, &services.account, &endpoint));
        assert!(!services.loading && services.form.is_none());
    }

    #[test]
    fn escape_cancels_a_running_command_and_a_result_closes_with_enter() {
        let mut services = services();
        services.stepped(
            "example.org".parse().unwrap(),
            "Add user".into(),
            Ok(step(Some(form()), CommandStatus::Executing)),
        );
        let cancel = services.on_key(key(KeyCode::Esc));
        assert!(matches!(
            cancel,
            Outcome::Request(
                Request::Execute {
                    action: CommandAction::Cancel,
                    form: None,
                    ..
                },
                _
            )
        ));
        assert!(services.form.is_none());

        services.stepped(
            "example.org".parse().unwrap(),
            "Stats".into(),
            Ok(step(None, CommandStatus::Completed)),
        );
        assert_eq!(services.on_key(key(KeyCode::Enter)), Outcome::Stay);
        assert!(services.form.is_none(), "back to the listing");
    }
}
