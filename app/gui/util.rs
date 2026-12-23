use std::borrow::Borrow;

use eframe::egui::{self, InnerResponse, Response, Ui};
use poll_promise::Promise;
use thunder_orchard::types::{Amount, TICKER};

use crate::app::App;

/// Format an amount, with its unit
pub fn show_amount(amount: Amount) -> String {
    format!("{amount} {TICKER}")
}

/// Format a number of bytes
pub fn show_size(bytes: usize) -> String {
    let bytes = bytes as f64;
    if bytes < 1024.0 {
        format!("{bytes} B")
    } else if bytes < 1024.0 * 1024.0 {
        format!("{:.1} KiB", bytes / 1024.0)
    } else {
        format!("{:.1} MiB", bytes / (1024.0 * 1024.0))
    }
}

/// Text input for an amount
pub fn amount_edit(ui: &mut Ui, text: &mut String, hint: &str) {
    ui.add_sized((130., 10.), |ui: &mut Ui| {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(text)
                    .hint_text(hint)
                    .desired_width(90.),
            );
            ui.label(TICKER);
        })
        .response
    });
}

/// Something that runs in the background, and shows its result
pub struct Task<T>
where
    T: Send + 'static,
{
    promise: Option<Promise<anyhow::Result<T>>>,
}

impl<T> Default for Task<T>
where
    T: Send + 'static,
{
    fn default() -> Self {
        Self { promise: None }
    }
}

impl<T> Task<T>
where
    T: Send + 'static,
{
    /// Forget the last result, and start again
    pub fn start<F>(&mut self, app: &App, f: F)
    where
        F: FnOnce(&App) -> anyhow::Result<T> + Send + 'static,
    {
        let app = app.clone();
        self.promise = Some(Promise::spawn_thread("gui-task", move || f(&app)));
    }

    /// Whether it was never started
    pub fn is_idle(&self) -> bool {
        self.promise.is_none()
    }

    pub fn is_running(&self) -> bool {
        self.promise
            .as_ref()
            .is_some_and(|promise| promise.ready().is_none())
    }

    /// Show a spinner or an error, or return the result
    pub fn show(&self, ui: &mut Ui) -> Option<&T> {
        match self.promise.as_ref()?.ready() {
            None => {
                ui.spinner();
                None
            }
            Some(Ok(value)) => Some(value),
            Some(Err(err)) => {
                ui.monospace_selectable_multiline(format!("{err:#}"));
                None
            }
        }
    }
}

// extension for InnerResponse<Response> and InnerResponse<Option<Response>>
pub trait InnerResponseExt {
    #[allow(dead_code)]
    fn join(self) -> Response;
}

impl InnerResponseExt for InnerResponse<Response> {
    fn join(self) -> Response {
        self.response | self.inner
    }
}

impl InnerResponseExt for InnerResponse<Option<Response>> {
    fn join(self) -> Response {
        match self.inner {
            Some(inner) => self.response | inner,
            None => self.response,
        }
    }
}

/// extension trait for egui::Ui
pub trait UiExt {
    fn monospace_selectable_singleline<Text>(
        &mut self,
        clip_text: bool,
        text: Text,
    ) -> Response
    where
        Text: Borrow<str>;

    fn monospace_selectable_multiline<Text>(&mut self, text: Text) -> Response
    where
        Text: Borrow<str>;
}

impl UiExt for Ui {
    fn monospace_selectable_singleline<Text>(
        &mut self,
        clip_text: bool,
        text: Text,
    ) -> Response
    where
        Text: Borrow<str>,
    {
        use egui::{TextEdit, TextStyle, Widget};
        let mut text: &str = text.borrow();
        TextEdit::singleline(&mut text)
            .font(TextStyle::Monospace)
            .clip_text(clip_text)
            .ui(self)
    }

    fn monospace_selectable_multiline<Text>(&mut self, text: Text) -> Response
    where
        Text: Borrow<str>,
    {
        use egui::{TextEdit, TextStyle, Widget};
        let mut text: &str = text.borrow();
        TextEdit::multiline(&mut text)
            .font(TextStyle::Monospace)
            .ui(self)
    }
}
