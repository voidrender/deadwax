//! The settings popup: options from `config.toml` that can change while the
//! app runs.

use super::login::normalize_server_url;
use super::playlists::TextPurpose;
use super::{App, Effect, Popup, Screen};
use crate::config::{Config, DiscordStatus};
use crate::subsonic::is_http_url;
use crate::ui::art::{ProtocolChoice, parse_protocol};
use crossterm::event::{KeyCode, KeyEvent};

/// The options the settings popup shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub discord: bool,
    pub discord_status: DiscordStatus,
    pub notifications: bool,
    /// Applies on the next start, since detecting it means querying the
    /// terminal, which can't happen while the app reads keys.
    pub image_protocol: ProtocolChoice,
    /// Other addresses for the server, tried when the one in use can't be
    /// reached.
    pub alternate_urls: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            discord: true,
            discord_status: DiscordStatus::default(),
            notifications: true,
            image_protocol: ProtocolChoice::Auto,
            alternate_urls: Vec::new(),
        }
    }
}

impl Settings {
    pub fn from_config(c: &Config) -> Self {
        Self {
            discord: c.discord,
            discord_status: c.discord_status,
            notifications: c.notifications,
            image_protocol: parse_protocol(c.image_protocol.as_deref()),
            alternate_urls: c.alternate_urls.clone(),
        }
    }

    /// Writes these options into `c`, leaving its other fields alone.
    pub fn apply_to(&self, c: &mut Config) {
        c.discord = self.discord;
        c.discord_status = self.discord_status;
        c.notifications = self.notifications;
        c.image_protocol = protocol_value(self.image_protocol).map(str::to_string);
        c.alternate_urls.clone_from(&self.alternate_urls);
    }
}

/// The rows of the popup, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Discord,
    DiscordStatus,
    Notifications,
    ImageProtocol,
    ServerAddresses,
}

pub const ROWS: [Row; 5] = [
    Row::Discord,
    Row::DiscordStatus,
    Row::Notifications,
    Row::ImageProtocol,
    Row::ServerAddresses,
];

/// Where the server addresses row sits in `ROWS`.
const ADDRESSES_ROW: usize = ROWS.len() - 1;

impl Row {
    pub fn label(self) -> &'static str {
        match self {
            Self::Discord => "Discord presence",
            Self::DiscordStatus => "Discord status",
            Self::Notifications => "Notifications",
            Self::ImageProtocol => "Album art",
            Self::ServerAddresses => "Server addresses",
        }
    }
}

const PROTOCOLS: [ProtocolChoice; 5] = [
    ProtocolChoice::Auto,
    ProtocolChoice::Kitty,
    ProtocolChoice::Iterm2,
    ProtocolChoice::Sixel,
    ProtocolChoice::Halfblocks,
];

/// How a protocol choice is written in `config.toml`. Auto is the default,
/// so it is left out of the file.
fn protocol_value(p: ProtocolChoice) -> Option<&'static str> {
    match p {
        ProtocolChoice::Auto => None,
        ProtocolChoice::Kitty => Some("kitty"),
        ProtocolChoice::Iterm2 => Some("iterm2"),
        ProtocolChoice::Sixel => Some("sixel"),
        ProtocolChoice::Halfblocks => Some("halfblocks"),
    }
}

pub fn protocol_label(p: ProtocolChoice) -> &'static str {
    match p {
        ProtocolChoice::Auto => "Auto",
        ProtocolChoice::Kitty => "Kitty",
        ProtocolChoice::Iterm2 => "iTerm2",
        ProtocolChoice::Sixel => "Sixel",
        ProtocolChoice::Halfblocks => "Half-blocks",
    }
}

const ADD_TITLE: &str = "Add server address";

fn add_prompt() -> Popup {
    Popup::TextInput {
        title: ADD_TITLE.into(),
        value: String::new(),
        on_submit: TextPurpose::AddServerAddress,
    }
}

fn step_protocol(p: ProtocolChoice, forward: bool) -> ProtocolChoice {
    let i = PROTOCOLS.iter().position(|&x| x == p).unwrap_or(0);
    let n = PROTOCOLS.len();
    PROTOCOLS[if forward {
        (i + 1) % n
    } else {
        (i + n - 1) % n
    }]
}

impl App {
    pub(super) fn open_settings(&mut self) -> Vec<Effect> {
        if self.screen != Screen::Main {
            return Vec::new();
        }
        self.help = false;
        self.popup = Some(Popup::Settings { sel: 0 });
        Vec::new()
    }

    /// Keys while the settings popup is open. Every change is saved at once.
    pub(super) fn settings_key(
        &mut self,
        sel: usize,
        key: KeyEvent,
    ) -> (Option<Popup>, Vec<Effect>) {
        let sel = sel.min(ROWS.len() - 1);
        let forward = match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'S') => return (None, Vec::new()),
            KeyCode::Char('j') | KeyCode::Down => {
                let sel = (sel + 1).min(ROWS.len() - 1);
                return (Some(Popup::Settings { sel }), Vec::new());
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let sel = sel.saturating_sub(1);
                return (Some(Popup::Settings { sel }), Vec::new());
            }
            KeyCode::Enter | KeyCode::Char(' ' | 'l') | KeyCode::Right => true,
            KeyCode::Char('h') | KeyCode::Left => false,
            _ => return (Some(Popup::Settings { sel }), Vec::new()),
        };
        if ROWS[sel] == Row::ServerAddresses {
            if !forward {
                return (Some(Popup::Settings { sel }), Vec::new());
            }
            self.address_note = None;
            self.pending_check = None;
            return (
                Some(Popup::Addresses { sel: 0 }),
                vec![Effect::RefreshActiveAddress],
            );
        }
        let s = &mut self.settings;
        match ROWS[sel] {
            Row::Discord => s.discord = !s.discord,
            Row::DiscordStatus => s.discord_status = s.discord_status.step(forward),
            Row::Notifications => s.notifications = !s.notifications,
            Row::ImageProtocol => s.image_protocol = step_protocol(s.image_protocol, forward),
            Row::ServerAddresses => {}
        }
        (
            Some(Popup::Settings { sel }),
            vec![Effect::SaveSettings(self.settings.clone())],
        )
    }

    /// Keys while the address list is open. Row 0 is the primary, then
    /// each alternate, then the row that adds one.
    pub(super) fn addresses_key(
        &mut self,
        sel: usize,
        key: KeyEvent,
    ) -> (Option<Popup>, Vec<Effect>) {
        let alternates = self.settings.alternate_urls.len();
        let add_row = alternates + 1;
        let sel = sel.min(add_row);
        let stay = |sel| (Some(Popup::Addresses { sel }), Vec::new());
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'h') | KeyCode::Left => {
                (Some(Popup::Settings { sel: ADDRESSES_ROW }), Vec::new())
            }
            KeyCode::Char('S') => (None, Vec::new()),
            KeyCode::Char('j') | KeyCode::Down => stay((sel + 1).min(add_row)),
            KeyCode::Char('k') | KeyCode::Up => stay(sel.saturating_sub(1)),
            KeyCode::Char('a') => (Some(add_prompt()), Vec::new()),
            KeyCode::Enter if sel == add_row => (Some(add_prompt()), Vec::new()),
            KeyCode::Char('d') | KeyCode::Delete if (1..=alternates).contains(&sel) => {
                let removed = self.settings.alternate_urls.remove(sel - 1);
                self.address_note = Some(format!("Removed {removed}"));
                self.pending_check = None;
                (
                    Some(Popup::Addresses { sel }),
                    vec![Effect::SaveSettings(self.settings.clone())],
                )
            }
            _ => stay(sel),
        }
    }

    /// Handles the text typed into the add address prompt. Bad input keeps
    /// the prompt open with the text intact so it can be fixed.
    pub(super) fn submit_address(&mut self, value: String) -> (Option<Popup>, Vec<Effect>) {
        let back = Some(Popup::Addresses {
            sel: self.settings.alternate_urls.len() + 1,
        });
        let url = normalize_server_url(&value);
        if url.is_empty() {
            return (back, Vec::new());
        }
        let reject = |app: &mut Self, msg: &str| {
            app.set_status(msg);
            (
                Some(Popup::TextInput {
                    title: ADD_TITLE.into(),
                    value,
                    on_submit: TextPurpose::AddServerAddress,
                }),
                Vec::new(),
            )
        };
        if !is_http_url(&url) {
            return reject(self, "That isn't a valid address");
        }
        let known = std::iter::once(&self.server)
            .chain(&self.settings.alternate_urls)
            .any(|u| normalize_server_url(u) == url);
        if known {
            return reject(self, "Already in the list");
        }
        self.settings.alternate_urls.push(url.clone());
        self.address_note = Some("Checking…".into());
        self.checks_sent += 1;
        let id = self.checks_sent;
        self.pending_check = Some(id);
        (
            Some(Popup::Addresses {
                sel: self.settings.alternate_urls.len(),
            }),
            vec![
                Effect::SaveSettings(self.settings.clone()),
                Effect::CheckAddress { url, id },
            ],
        )
    }

    /// Whether the album art choice differs from the one this run started
    /// with, so it needs a restart.
    pub fn image_protocol_pending(&self) -> bool {
        self.settings.image_protocol != self.image_protocol_at_start
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppEvent;
    use crossterm::event::KeyModifiers;

    fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn sel(app: &App) -> Option<usize> {
        match app.popup {
            Some(Popup::Settings { sel }) => Some(sel),
            _ => None,
        }
    }

    #[test]
    fn capital_s_opens_and_closes_settings() {
        let mut app = App::logged_in("s");
        key(&mut app, KeyCode::Char('S'));
        assert_eq!(sel(&app), Some(0));
        key(&mut app, KeyCode::Char('S'));
        assert_eq!(sel(&app), None);
    }

    #[test]
    fn toggles_save_right_away() {
        let mut app = App::logged_in("s");
        key(&mut app, KeyCode::Char('S'));
        let fx = key(&mut app, KeyCode::Enter);
        assert!(!app.settings.discord);
        assert_eq!(fx, [Effect::SaveSettings(app.settings.clone())]);

        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char(' '));
        assert!(!app.settings.notifications);

        // Other keys leave it open and change nothing.
        assert!(key(&mut app, KeyCode::Char('x')).is_empty());
        assert_eq!(sel(&app), Some(2));
    }

    #[test]
    fn album_art_cycles_both_ways_and_flags_a_restart() {
        let mut app = App::logged_in("s");
        key(&mut app, KeyCode::Char('S'));
        for _ in 0..6 {
            key(&mut app, KeyCode::Down);
        }
        assert_eq!(sel(&app), Some(ROWS.len() - 1));
        key(&mut app, KeyCode::Up);
        assert_eq!(sel(&app), Some(3));
        assert!(!app.image_protocol_pending());
        key(&mut app, KeyCode::Left);
        assert_eq!(app.settings.image_protocol, ProtocolChoice::Halfblocks);
        assert!(app.image_protocol_pending());
        key(&mut app, KeyCode::Right);
        assert_eq!(app.settings.image_protocol, ProtocolChoice::Auto);
        assert!(!app.image_protocol_pending());
    }

    #[test]
    fn discord_status_cycles_both_ways() {
        let mut app = App::logged_in("s");
        key(&mut app, KeyCode::Char('S'));
        key(&mut app, KeyCode::Down);
        let fx = key(&mut app, KeyCode::Enter);
        assert_eq!(app.settings.discord_status, DiscordStatus::Album);
        assert_eq!(fx, [Effect::SaveSettings(app.settings.clone())]);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.settings.discord_status, DiscordStatus::Song);
        key(&mut app, KeyCode::Right);
        assert_eq!(app.settings.discord_status, DiscordStatus::Artist);
        key(&mut app, KeyCode::Left);
        assert_eq!(app.settings.discord_status, DiscordStatus::Song);
    }

    #[test]
    fn settings_round_trip_through_the_config() {
        let mut c: Config = toml::from_str("server_url = \"https://x\"\nusername = \"a\"").unwrap();
        let s = Settings {
            discord: false,
            discord_status: DiscordStatus::Song,
            notifications: false,
            image_protocol: ProtocolChoice::Iterm2,
            alternate_urls: vec!["https://y".into()],
        };
        s.apply_to(&mut c);
        assert_eq!(c.image_protocol.as_deref(), Some("iterm2"));
        assert_eq!(c.discord_status, DiscordStatus::Song);
        assert_eq!(Settings::from_config(&c), s);
        Settings::default().apply_to(&mut c);
        assert_eq!(c.image_protocol, None);
    }

    #[test]
    fn not_on_the_login_screen() {
        let mut app = App::login_screen("", "");
        key(&mut app, KeyCode::Char('S'));
        assert_eq!(sel(&app), None);
    }

    const ALT: &str = "https://alt.example";

    fn addresses_sel(app: &App) -> Option<usize> {
        match app.popup {
            Some(Popup::Addresses { sel }) => Some(sel),
            _ => None,
        }
    }

    /// An app with the address list open and one alternate.
    fn with_list() -> App {
        let mut app = App::logged_in("https://home.lan");
        app.settings.alternate_urls = vec![ALT.into()];
        app.popup = Some(Popup::Addresses { sel: 0 });
        app
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            key(app, KeyCode::Char(c));
        }
    }

    #[test]
    fn server_addresses_row_opens_list() {
        let mut app = App::logged_in("s");
        app.address_note = Some("old".into());
        key(&mut app, KeyCode::Char('S'));
        for _ in 0..ROWS.len() {
            key(&mut app, KeyCode::Down);
        }
        assert_eq!(ROWS[ROWS.len() - 1], Row::ServerAddresses);
        let fx = key(&mut app, KeyCode::Enter);
        assert_eq!(app.popup, Some(Popup::Addresses { sel: 0 }));
        assert_eq!(fx, [Effect::RefreshActiveAddress]);
        assert_eq!(app.address_note, None);
    }

    #[test]
    fn add_appends_saves_and_checks() {
        let mut app = with_list();
        key(&mut app, KeyCode::Char('a'));
        assert!(matches!(app.popup, Some(Popup::TextInput { .. })));
        type_text(&mut app, "tail.example");
        let fx = key(&mut app, KeyCode::Enter);
        let url = "https://tail.example".to_string();
        assert_eq!(app.settings.alternate_urls, [ALT.to_string(), url.clone()]);
        assert_eq!(addresses_sel(&app), Some(2));
        assert_eq!(app.address_note.as_deref(), Some("Checking…"));
        assert_eq!(
            fx,
            [
                Effect::SaveSettings(app.settings.clone()),
                Effect::CheckAddress { url, id: 1 }
            ]
        );
    }

    #[test]
    fn add_rejects_duplicate_and_invalid_input() {
        for (input, status) in [
            ("home.lan", "Already in the list"),
            ("https://alt.example/", "Already in the list"),
            ("ftp://x", "That isn't a valid address"),
        ] {
            let mut app = with_list();
            key(&mut app, KeyCode::Char('a'));
            type_text(&mut app, input);
            let fx = key(&mut app, KeyCode::Enter);
            assert!(fx.is_empty(), "{input}");
            assert!(
                matches!(&app.popup, Some(Popup::TextInput { value, .. }) if value == input),
                "{input}"
            );
            assert_eq!(app.status_text(), Some(status), "{input}");
            assert_eq!(app.settings.alternate_urls, [ALT], "{input}");
        }
    }

    #[test]
    fn blank_add_and_esc_return_to_list() {
        for code in [KeyCode::Enter, KeyCode::Esc] {
            let mut app = with_list();
            key(&mut app, KeyCode::Char('a'));
            type_text(&mut app, "  ");
            let fx = key(&mut app, code);
            assert!(fx.is_empty());
            assert!(addresses_sel(&app).is_some(), "{code:?}");
        }
    }

    #[test]
    fn d_removes_alternate_but_not_primary() {
        let mut app = with_list();
        assert!(key(&mut app, KeyCode::Char('d')).is_empty());
        assert_eq!(app.settings.alternate_urls, [ALT]);
        key(&mut app, KeyCode::Down);
        let fx = key(&mut app, KeyCode::Char('d'));
        assert!(app.settings.alternate_urls.is_empty());
        assert_eq!(fx, [Effect::SaveSettings(app.settings.clone())]);
        assert_eq!(
            app.address_note.as_deref(),
            Some("Removed https://alt.example")
        );
        assert_eq!(addresses_sel(&app), Some(1));
    }

    #[test]
    fn esc_returns_to_settings() {
        let mut app = with_list();
        assert!(key(&mut app, KeyCode::Esc).is_empty());
        assert_eq!(sel(&app), Some(ROWS.len() - 1));
    }

    fn checked(id: u64) -> AppEvent {
        AppEvent::AddressChecked {
            id,
            reachable: true,
        }
    }

    /// Adds tail.example and returns the ID of the check it sends.
    fn add_tail(app: &mut App) -> u64 {
        key(app, KeyCode::Char('a'));
        type_text(app, "tail.example");
        key(app, KeyCode::Enter)
            .into_iter()
            .find_map(|e| match e {
                Effect::CheckAddress { id, .. } => Some(id),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn address_check_note_follows_the_pending_address() {
        // A result that lands while the next prompt is open still counts.
        let mut app = with_list();
        let id = add_tail(&mut app);
        key(&mut app, KeyCode::Char('a'));
        app.handle_event(checked(id));
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.address_note.as_deref(), Some("Reachable"));

        // A removal since then wins over the late result.
        let mut app = with_list();
        let id = add_tail(&mut app);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Char('d'));
        app.handle_event(checked(id));
        assert_eq!(
            app.address_note.as_deref(),
            Some("Removed https://alt.example")
        );

        // Reopening the list drops a check from before.
        let mut app = with_list();
        let id = add_tail(&mut app);
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Enter);
        app.handle_event(checked(id));
        assert_eq!(app.address_note, None);

        // A result for a check that wasn't just sent is ignored.
        let mut app = with_list();
        app.handle_event(checked(7));
        assert_eq!(app.address_note, None);
    }

    #[test]
    fn readding_an_address_ignores_its_first_check() {
        let mut app = with_list();
        let first = add_tail(&mut app);
        key(&mut app, KeyCode::Char('d'));
        let second = add_tail(&mut app);
        app.handle_event(checked(first));
        assert_eq!(app.address_note.as_deref(), Some("Checking…"));
        app.handle_event(checked(second));
        assert_eq!(app.address_note.as_deref(), Some("Reachable"));
    }
}
