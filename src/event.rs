use crate::touch::TouchSample;

pub(crate) enum AppEvent {
    Libinput(::input::event::Event),
    Touch(TouchSample),
    FocusChanged { class: String, title: String, window: String },
    /// SIGUSR1: save the current frame to $XDG_RUNTIME_DIR/tiny-dfr/bar.png.
    Screenshot,
    T3Changed,
    ConfigReload,
    Tick,
}
