use super::*;
use crate::test_support::CoreRuntime;

pub(super) fn fixture(
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, CoreRuntime, Entity<Settings>) {
    cx.update(|cx| {
        rivu_ui::theme::set_palette(rivu_presentation::theme::palette(Theme::default()), cx);
        rivu_ui::theme::set_typography(
            gpui::font("sans-serif"),
            crate::gui::appearance::fonts::SYMBOLS_FAMILY,
            12,
            cx,
        );
    });
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    Config {
        volume: 0.0,
        ffmpeg_enabled: false,
        mpris_enabled: false,
        ..Config::default()
    }
    .save_fixture(&path)
    .unwrap();
    let runtime = CoreRuntime::start(directory.path(), &path).unwrap();
    let config = runtime.handle.editable_config_snapshot();
    let context = super::super::feature::FeatureContext::for_test(runtime.handle.clone());
    let settings = cx.new(|cx| {
        Settings::new(
            context,
            Arc::new(ArtworkManager::new(directory.path())),
            Arc::new(Vec::new()),
            ("disabled".into(), "disabled".into()),
            1.0,
            cx,
        )
    });
    settings.update(cx, |this, cx| {
        this.initialize_settings(cx);
        this.reset(&config, cx);
        this.active = true;
    });
    (directory, runtime, settings)
}

pub(super) struct SettingsWindow(Entity<Settings>);
pub(super) fn open_window(
    cx: &mut TestAppContext,
    settings: &Entity<Settings>,
) -> WindowHandle<SettingsWindow> {
    let settings = settings.clone();
    cx.add_window(move |_, _| SettingsWindow(settings))
}
impl Render for SettingsWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}
