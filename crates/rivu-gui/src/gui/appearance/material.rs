//! Persisted material preferences with immediate preview; semantic theme colors stay independent.
use crate::gui::artwork::cover_cache::CoverBlurFrame;
use crate::gui::shell::panels::PanelKind;
use gpui::{prelude::*, *};
use rivu_format::config::material::MaterialParameter;
use rivu_format::config::{
    MaterialChange, MaterialParameters, MaterialPreferences, MaterialPreset,
};
use rivu_format::palette::Palette;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum MaterialGroup {
    Texture,
    Water,
    Experimental,
}

impl MaterialGroup {
    pub const ALL: [Self; 3] = [Self::Texture, Self::Water, Self::Experimental];

    pub fn label(self) -> &'static str {
        match self {
            Self::Texture => "material-group-texture",
            Self::Water => "material-group-water",
            Self::Experimental => "material-group-experimental",
        }
    }
}

pub(in crate::gui) trait MaterialAppearance: Sized {
    const ALL: [Self; 26];

    fn group(self) -> MaterialGroup;
    fn spec(self) -> &'static MaterialSpec;
    fn current(cx: &App) -> Option<Self>;
    fn label(self) -> &'static str;
    fn is_texture(&self) -> bool;
    fn is_procedural_water(&self) -> bool;
    fn motion(self, speed: f32, window: &Window, cx: &App) -> bool;
    fn motion_enabled(self, speed: f32, reduce_motion: bool, visible: bool) -> bool;
    fn backdrop(
        self,
        theme: &'static Palette,
        image: Option<Img>,
        reflections: Option<[Img; 16]>,
        motion: bool,
    ) -> Div;
    fn panel(
        self,
        panel: Stateful<Div>,
        kind: &str,
        theme: &'static Palette,
        image: Option<Img>,
        motion: bool,
    ) -> Stateful<Div>;
    fn floating(self, surface: Stateful<Div>, theme: &'static Palette, cx: &App) -> Stateful<Div>;
}

/// Panel interactions expose the scene only while materials are enabled.
pub(in crate::gui) fn surface(cx: &App) -> rivu_ui::SurfaceStyle {
    match cx.try_global::<MaterialSession>() {
        Some(session) if session.enabled => {
            rivu_ui::SurfaceStyle::Translucent(session.interaction_background_strength)
        }
        _ => rivu_ui::SurfaceStyle::Opaque,
    }
}

pub(in crate::gui) fn plot_background_alpha(cx: &App) -> f32 {
    match surface(cx) {
        rivu_ui::SurfaceStyle::Opaque => 1.,
        rivu_ui::SurfaceStyle::Translucent(strength) => 0.7 + 0.3 * strength,
    }
}

pub(in crate::gui) fn button<T: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    cx: &mut Context<T>,
    action: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    rivu_ui::button_on_surface(id, label, surface(cx), cx, action)
}

impl MaterialAppearance for MaterialPreset {
    fn group(self) -> MaterialGroup {
        match self {
            Self::Satin
            | Self::Atmosphere
            | Self::Glass
            | Self::Stage
            | Self::Mist
            | Self::Frost => MaterialGroup::Texture,
            Self::Ripple | Self::StillWater | Self::Stream | Self::Lake | Self::Crystal => {
                MaterialGroup::Water
            }
            _ => MaterialGroup::Experimental,
        }
    }

    const ALL: [Self; 26] = {
        let mut ids = [MATERIALS[0].id; 26];
        let mut index = 0;
        while index < MATERIALS.len() {
            ids[index] = MATERIALS[index].id;
            index += 1;
        }
        ids
    };

    fn spec(self) -> &'static MaterialSpec {
        &MATERIALS[material_slot(self)]
    }

    fn current(cx: &App) -> Option<Self> {
        cx.try_global::<MaterialSession>()
            .and_then(|session| session.enabled.then_some(session.material))
    }

    fn label(self) -> &'static str {
        self.spec().menu_label
    }

    fn is_texture(&self) -> bool {
        matches!(
            self.spec().family,
            CompositionFamily::Image | CompositionFamily::ProceduralWater
        )
    }

    fn is_procedural_water(&self) -> bool {
        self.spec().family == CompositionFamily::ProceduralWater
    }

    fn motion(self, speed: f32, window: &Window, cx: &App) -> bool {
        self.motion_enabled(speed, cx.reduce_motion(), window.is_visible())
    }

    fn motion_enabled(self, speed: f32, reduce_motion: bool, visible: bool) -> bool {
        (self.is_texture()
            || matches!(
                self,
                Self::Spring | Self::Glint | Self::Ripple | Self::Mirror
            ))
            && speed.is_finite()
            && speed > 0.
            && !reduce_motion
            && visible
    }

    fn backdrop(
        self,
        theme: &'static Palette,
        image: Option<Img>,
        reflections: Option<[Img; 16]>,
        motion: bool,
    ) -> Div {
        match self {
            Self::Spring => return super::flow::spring(theme, image, motion),
            Self::Glint => return super::flow::glint(theme, image, motion),
            Self::Ripple => return super::water::ripple(theme, image, motion),
            Self::Mirror => return super::water::mirror(theme, reflections, motion),
            _ => {}
        }
        let mut layer = div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .overflow_hidden()
            .bg(linear_gradient(
                135.,
                linear_color_stop(rgb(theme.bg), 0.),
                linear_color_stop(rgb(theme.control), 1.),
            ));
        if self == Self::Glass {
            if let Some(image) = image {
                layer = layer.child(image.size_full().object_fit(ObjectFit::Cover).opacity(0.48));
            }
            layer = layer.child(div().absolute().size_full().bg(rgb(theme.bg).alpha(0.18)));
        }
        layer
    }

    fn panel(
        self,
        panel: Stateful<Div>,
        kind: &str,
        theme: &'static Palette,
        image: Option<Img>,
        motion: bool,
    ) -> Stateful<Div> {
        let playback = matches!(
            PanelKind::from_key(kind),
            Some(PanelKind::Transport | PanelKind::Artwork)
        );
        let image_backed = playback && matches!(self, Self::Atmosphere | Self::Stage);
        let light = theme.bg > 0x808080;
        let (top, bottom) = match self {
            Self::Glass => (0.60, 0.78),
            Self::Stage if playback => (0.22, 0.65),
            Self::Atmosphere if playback => (0.48, 0.78),
            Self::Spring if light => (0.78, 0.90),
            Self::Spring => (0.58, 0.76),
            Self::Glint => (1.0, 1.0),
            Self::Ripple => (0.58, 0.78),
            Self::Mirror if playback => (0.38, 0.78),
            Self::Mirror => (0.76, 0.94),
            _ => (0.94, 1.0),
        };
        let border = match self {
            Self::Mist => rgb(theme.structure_border).alpha(0.15),
            Self::Stage if playback => rgb(theme.accent).alpha(0.42),
            Self::Stage => rgb(theme.structure_border).alpha(0.35),
            Self::Spring => rgb(theme.accent).alpha(if light { 0.22 } else { 0.28 }),
            Self::Glint | Self::Ripple => rgb(theme.border).alpha(0.),
            Self::Mirror => rgb(theme.structure_border).alpha(0.35),
            _ => rgb(theme.border).alpha(if light { 0.35 } else { 0.48 }),
        };
        let mut panel = panel.bg(rgb(theme.panel)).border_color(border);
        if matches!(self, Self::Spring | Self::Ripple) {
            panel = panel.rounded_none();
        }
        if image_backed && let Some(image) = image {
            panel = panel.child(image.absolute().size_full().object_fit(ObjectFit::Cover));
        }
        // Paint decorative layers before content. Alpha never applies to text or hitboxes.
        if matches!(
            self,
            Self::Glass | Self::Spring | Self::Glint | Self::Ripple | Self::Mirror
        ) {
            panel = panel.bg(transparent_black());
        }
        if self != Self::Glint {
            let tint = div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(linear_gradient(
                    145.,
                    linear_color_stop(rgb(theme.control).alpha(top), 0.),
                    linear_color_stop(rgb(theme.panel).alpha(bottom), 1.),
                ));
            panel = panel.child(tint);
        }
        panel = match self {
            Self::Spring => panel.child(super::flow::spring_panel(theme, playback, motion)),
            Self::Glint => panel.child(super::flow::glint_panel(theme, playback, motion)),
            Self::Ripple => panel.child(super::water::ripple_panel(theme, playback, motion)),
            Self::Mirror => panel.child(super::water::mirror_panel(theme, playback, motion)),
            _ => panel,
        };
        if matches!(
            self,
            Self::Satin | Self::Atmosphere | Self::Glass | Self::Stage
        ) {
            panel = panel.child(div().absolute().top_0().left_0().w_full().h(px(1.)).bg(
                rgb(if light { 0xffffff } else { theme.text }).alpha(if playback {
                    0.12
                } else {
                    0.055
                }),
            ));
        }
        panel
    }

    fn floating(self, surface: Stateful<Div>, theme: &'static Palette, cx: &App) -> Stateful<Div> {
        let alpha = plot_background_alpha(cx);
        surface
            .bg(linear_gradient(
                155.,
                linear_color_stop(rgb(theme.control).alpha(alpha), 0.),
                linear_color_stop(rgb(theme.panel).alpha(alpha), 1.),
            ))
            .border_color(rgb(theme.border).alpha(if self == Self::Mist { 0.35 } else { 0.65 }))
    }
}

pub(in crate::gui) trait MaterialParametersAppearance: Sized {
    fn cg_water_params(
        self,
        material: MaterialPreset,
        phase: f32,
        light_mode: bool,
    ) -> CgWaterParams;
    fn cg_water_motion(self, motion: bool) -> bool;
    fn current(cx: &App) -> Self;
    fn effective_backdrop_blur(self, scale: f32) -> f32;
}

impl MaterialParametersAppearance for MaterialParameters {
    /// Procedural water reuses the shared 0..16 wave range, not image displacement units.
    fn cg_water_params(
        self,
        material: MaterialPreset,
        phase: f32,
        light_mode: bool,
    ) -> CgWaterParams {
        let unit = |value: f32| {
            if value.is_finite() {
                value.clamp(0., 1.)
            } else {
                0.
            }
        };
        CgWaterParams {
            phase,
            amplitude: unit(self.wave / 16.),
            highlight: unit(self.highlight),
            light_mode,
            style: match material {
                MaterialPreset::Stream => CgWaterStyle::Stream,
                MaterialPreset::Lake => CgWaterStyle::Lake,
                MaterialPreset::Rain => CgWaterStyle::Rain,
                MaterialPreset::Garden => CgWaterStyle::Garden,
                MaterialPreset::Crystal => CgWaterStyle::Crystal,
                MaterialPreset::StillWater => CgWaterStyle::Still,
                _ => CgWaterStyle::Perspective,
            },
        }
    }

    fn cg_water_motion(self, motion: bool) -> bool {
        motion && self.speed > 0. && self.wave > 0.
    }

    fn current(cx: &App) -> Self {
        MaterialSession::current(cx).settings
    }

    /// UI values remain logical pixels. The backend accepts at most 32 physical
    /// pixels, so express the effective logical value before painting a panel.
    fn effective_backdrop_blur(self, scale: f32) -> f32 {
        if !scale.is_finite() || scale <= 0. || !self.backdrop_blur.is_finite() {
            return 0.;
        }
        self.backdrop_blur.max(0.).min(32. / scale)
    }
}

pub(in crate::gui) trait MaterialParameterAppearance {
    fn relevant(self, material: MaterialPreset) -> bool;
    fn label(self, material: MaterialPreset) -> &'static str;
    fn step(self) -> f32;
}

impl MaterialParameterAppearance for MaterialParameter {
    fn relevant(self, material: MaterialPreset) -> bool {
        !material.is_procedural_water()
            || matches!(
                self,
                Self::Alpha | Self::Wave | Self::Highlight | Self::Speed
            )
    }

    fn label(self, material: MaterialPreset) -> &'static str {
        if material.is_procedural_water() {
            match self {
                Self::Wave => return "texture-cg-wave",
                Self::Highlight => return "texture-cg-highlight",
                _ => {}
            }
        }
        match self {
            Self::Alpha => "texture-alpha",
            Self::Feather => "texture-feather",
            Self::Highlight => "texture-highlight",
            Self::Grain => "texture-grain",
            Self::Steps => "texture-steps",
            Self::Wave => "texture-wave",
            Self::CoverBlur => "texture-cover-blur",
            Self::BackdropBlur => "texture-backdrop-blur",
            Self::EdgeFade => "texture-edge-fade",
            Self::Transition => "texture-transition",
            Self::Speed => "texture-speed",
        }
    }

    fn step(self) -> f32 {
        match self {
            Self::Alpha | Self::Feather | Self::Highlight | Self::EdgeFade => 0.05,
            Self::Grain => 0.02,
            Self::Steps | Self::CoverBlur | Self::BackdropBlur => 1.,
            Self::Wave => 0.5,
            Self::Transition | Self::Speed => 0.1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gui) enum CompositionFamily {
    Surface,
    Image,
    ProceduralWater,
}

pub(in crate::gui) struct MaterialSpec {
    pub id: MaterialPreset,
    pub menu_label: &'static str,
    pub family: CompositionFamily,
    pub artwork_root: bool,
    pub artwork_playback: bool,
}

/// Fixed GUI slots, explicitly keyed by domain identity rather than enum representation.
/// Exhaustiveness makes adding a domain preset require a deliberate GUI mapping.
fn material_slot(material: MaterialPreset) -> usize {
    match material {
        MaterialPreset::Satin => 0,
        MaterialPreset::Atmosphere => 1,
        MaterialPreset::Glass => 2,
        MaterialPreset::Stage => 3,
        MaterialPreset::Mist => 4,
        MaterialPreset::Spring => 5,
        MaterialPreset::Glint => 6,
        MaterialPreset::Ripple => 7,
        MaterialPreset::Mirror => 8,
        MaterialPreset::Gradient => 9,
        MaterialPreset::Feather => 10,
        MaterialPreset::Sheen => 11,
        MaterialPreset::EdgeFade => 12,
        MaterialPreset::Aura => 13,
        MaterialPreset::Water => 14,
        MaterialPreset::Grain => 15,
        MaterialPreset::Dissolve => 16,
        MaterialPreset::Frost => 17,
        MaterialPreset::Storybook => 18,
        MaterialPreset::CgWater => 19,
        MaterialPreset::StillWater => 20,
        MaterialPreset::Stream => 21,
        MaterialPreset::Lake => 22,
        MaterialPreset::Rain => 23,
        MaterialPreset::Garden => 24,
        MaterialPreset::Crystal => 25,
    }
}

pub(in crate::gui) const MATERIALS: [MaterialSpec; 26] = [
    MaterialSpec {
        id: MaterialPreset::Satin,
        menu_label: "material-satin",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Atmosphere,
        menu_label: "material-atmosphere",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Glass,
        menu_label: "material-glass",
        family: CompositionFamily::Surface,
        artwork_root: true,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Stage,
        menu_label: "material-stage",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Mist,
        menu_label: "material-mist",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Spring,
        menu_label: "material-spring",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Glint,
        menu_label: "material-glint",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Ripple,
        menu_label: "material-ripple",
        family: CompositionFamily::Surface,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Mirror,
        menu_label: "material-mirror",
        family: CompositionFamily::Surface,
        artwork_root: true,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Gradient,
        menu_label: "material-gradient",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Feather,
        menu_label: "material-feather",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Sheen,
        menu_label: "material-sheen",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::EdgeFade,
        menu_label: "material-edge-fade",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Aura,
        menu_label: "material-aura",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Water,
        menu_label: "material-water",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Grain,
        menu_label: "material-grain",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Dissolve,
        menu_label: "material-dissolve",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::Frost,
        menu_label: "material-frost",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Storybook,
        menu_label: "material-storybook",
        family: CompositionFamily::Image,
        artwork_root: true,
        artwork_playback: true,
    },
    MaterialSpec {
        id: MaterialPreset::CgWater,
        menu_label: "material-cg-water",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::StillWater,
        menu_label: "material-still-water",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Stream,
        menu_label: "material-stream",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Lake,
        menu_label: "material-lake",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Rain,
        menu_label: "material-rain",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Garden,
        menu_label: "material-garden",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
    MaterialSpec {
        id: MaterialPreset::Crystal,
        menu_label: "material-crystal",
        family: CompositionFamily::ProceduralWater,
        artwork_root: false,
        artwork_playback: false,
    },
];

impl MaterialSpec {
    pub(in crate::gui) fn artwork_demand(&self, visible: bool, playback_panel: bool) -> bool {
        visible && (self.artwork_root || self.artwork_playback && playback_panel)
    }

    pub(in crate::gui) fn controls(&self) -> impl Iterator<Item = MaterialParameter> + '_ {
        MaterialParameter::ALL
            .into_iter()
            .filter(move |parameter| self.id.is_texture() && parameter.relevant(self.id))
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::gui) enum MaterialIntent {
    SetEnabled(bool),
    SetDefaultArtworkFallback(bool),
    SetInteractionBackgroundStrength(f32),
    Select(MaterialPreset),
    Reset(MaterialPreset),
    Set {
        material: MaterialPreset,
        parameter: MaterialParameter,
        value: f32,
    },
}

pub(in crate::gui) struct MaterialSession {
    pub enabled: bool,
    pub default_artwork_fallback: bool,
    pub interaction_background_strength: f32,
    pub material: MaterialPreset,
    pub settings: MaterialParameters,
    saved: [Option<MaterialParameters>; MATERIALS.len()],
    pending: usize,
}
impl Default for MaterialSession {
    fn default() -> Self {
        Self {
            enabled: false,
            default_artwork_fallback: true,
            interaction_background_strength: MaterialPreferences::default()
                .interaction_background_strength,
            material: MaterialPreset::Satin,
            settings: MaterialParameters::preset(MaterialPreset::Satin),
            saved: [None; MATERIALS.len()],
            pending: 0,
        }
    }
}
impl Global for MaterialSession {}
impl MaterialSession {
    pub(in crate::gui) fn restore(&mut self, previous: MaterialSnapshot) {
        self.enabled = previous.enabled;
        self.default_artwork_fallback = previous.default_artwork_fallback;
        self.interaction_background_strength = previous.interaction_background_strength;
        self.material = previous.material;
        self.settings = previous.settings;
    }

    pub(in crate::gui) fn from_preferences(preferences: &MaterialPreferences) -> Self {
        let mut session = Self::default();
        session.load_preferences(preferences);
        session
    }

    fn load_preferences(&mut self, preferences: &MaterialPreferences) {
        self.enabled = preferences.enabled;
        self.default_artwork_fallback = preferences.default_artwork_fallback;
        self.interaction_background_strength = preferences.interaction_background_strength;
        self.material = preferences.selected;
        self.saved.fill(None);
        for (&preset, &parameters) in &preferences.presets {
            self.saved[material_slot(preset)] = Some(parameters);
        }
        self.settings = self.saved[material_slot(self.material)]
            .unwrap_or_else(|| MaterialParameters::preset(self.material));
    }

    pub(in crate::gui) fn reconcile(&mut self, preferences: &MaterialPreferences) {
        // Intermediate config publications cannot replace newer immediate previews.
        if self.pending == 0 {
            self.load_preferences(preferences);
        }
    }

    pub(in crate::gui) fn begin_save(&mut self) {
        self.pending += 1;
    }

    pub(in crate::gui) fn finish_save(&mut self, preferences: &MaterialPreferences) {
        self.pending -= 1;
        self.reconcile(preferences);
    }

    pub(in crate::gui) fn change(&self, intent: MaterialIntent) -> MaterialChange {
        match intent {
            MaterialIntent::SetEnabled(enabled) => MaterialChange::SetEnabled(enabled),
            MaterialIntent::SetDefaultArtworkFallback(enabled) => {
                MaterialChange::SetDefaultArtworkFallback(enabled)
            }
            MaterialIntent::SetInteractionBackgroundStrength(strength) => {
                MaterialChange::SetInteractionBackgroundStrength(strength)
            }
            MaterialIntent::Select(material) => MaterialChange::Select(material),
            MaterialIntent::Reset(material) => MaterialChange::Reset(material),
            MaterialIntent::Set {
                material,
                parameter,
                value,
            } => MaterialChange::SetParameter {
                preset: material,
                parameter,
                value,
            },
        }
    }

    pub(in crate::gui) fn current(cx: &App) -> MaterialSnapshot {
        cx.try_global::<Self>()
            .map(Self::snapshot)
            .unwrap_or_else(|| Self::default().snapshot())
    }

    fn snapshot(&self) -> MaterialSnapshot {
        MaterialSnapshot {
            enabled: self.enabled,
            default_artwork_fallback: self.default_artwork_fallback,
            interaction_background_strength: self.interaction_background_strength,
            material: self.material,
            settings: self.settings,
        }
    }

    #[cfg(test)]
    fn modified(&self) -> bool {
        self.snapshot().modified()
    }

    pub(in crate::gui) fn apply(&mut self, intent: MaterialIntent) -> bool {
        match intent {
            MaterialIntent::SetEnabled(enabled) => {
                if self.enabled == enabled {
                    return false;
                }
                self.enabled = enabled;
                true
            }
            MaterialIntent::SetDefaultArtworkFallback(enabled) => {
                if self.default_artwork_fallback == enabled {
                    return false;
                }
                self.default_artwork_fallback = enabled;
                true
            }
            MaterialIntent::SetInteractionBackgroundStrength(strength) => {
                if !strength.is_finite()
                    || !(0.0..=1.0).contains(&strength)
                    || self.interaction_background_strength == strength
                {
                    return false;
                }
                self.interaction_background_strength = strength;
                true
            }
            MaterialIntent::Select(material) => {
                if self.material == material {
                    return false;
                }
                self.saved[material_slot(self.material)] = Some(self.settings);
                self.material = material;
                self.settings = self.saved[material_slot(material)]
                    .unwrap_or_else(|| MaterialParameters::preset(material));
                true
            }
            MaterialIntent::Reset(material) if material == self.material => {
                let defaults = MaterialParameters::preset(material);
                let changed = self.settings != defaults;
                self.settings = defaults;
                changed
            }
            MaterialIntent::Set {
                material,
                parameter,
                value,
            } if material == self.material
                && material.is_texture()
                && parameter.relevant(material)
                && parameter.accepts(value) =>
            {
                if parameter.value(self.settings) == value {
                    return false;
                }
                parameter.set(&mut self.settings, value);
                true
            }
            _ => false,
        }
    }
}

/// Frame sampling copies only active values, never the per-preset preferences.
pub(in crate::gui) struct MaterialSnapshot {
    pub enabled: bool,
    pub default_artwork_fallback: bool,
    pub interaction_background_strength: f32,
    pub material: MaterialPreset,
    pub settings: MaterialParameters,
}

impl MaterialSnapshot {
    pub fn modified(&self) -> bool {
        let defaults = MaterialParameters::preset(self.material);
        self.material.spec().controls().any(|parameter| {
            (parameter.value(self.settings) - parameter.value(defaults)).abs()
                > parameter.step() * 0.0001
        })
    }
}

/// Render-local composition facts. Only `sample` may advance Atmosphere;
/// consumers create fresh image elements from these shared source handles.
pub(in crate::gui) struct MaterialFrame {
    pub material: Option<MaterialPreset>,
    pub settings: MaterialParameters,
    pub motion: bool,
    previous: Option<std::sync::Arc<RenderImage>>,
    current: Option<std::sync::Arc<RenderImage>>,
    weight: f32,
    texture_fallback: Option<std::sync::Arc<RenderImage>>,
    pub(in crate::gui) cover_blur: Option<CoverBlurFrame>,
    surface: Option<crate::gui::artwork::ArtworkSource>,
    fallback: Option<crate::gui::artwork::DefaultArtwork>,
}

impl MaterialFrame {
    pub(in crate::gui) fn sample(
        atmosphere: &Entity<super::ambient::Atmosphere>,
        default_artwork: &Entity<crate::gui::artwork::DefaultArtwork>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let session = MaterialSession::current(cx);
        let settings = session.settings;
        let Some(material) = MaterialPreset::current(cx) else {
            atmosphere.read(cx).cover_blur.clear(window);
            return Self {
                material: None,
                settings,
                motion: false,
                previous: None,
                current: None,
                weight: 1.,
                texture_fallback: None,
                cover_blur: None,
                surface: None,
                fallback: None,
            };
        };
        let motion = material.motion(settings.speed, window, cx);
        let (previous, current, weight, surface) = atmosphere.update(cx, |atmosphere, cx| {
            if material.spec().family == CompositionFamily::Image {
                let (previous, current, weight) = atmosphere.transition_sources(
                    std::time::Duration::from_secs_f32(settings.transition_seconds),
                    motion,
                    window,
                    cx,
                );
                (previous, current, weight, atmosphere.source())
            } else {
                (None, None, 1., atmosphere.source())
            }
        });
        let fallback = (session.default_artwork_fallback
            && (material.spec().artwork_root || material.spec().artwork_playback))
            .then(|| default_artwork.read(cx).clone());
        let image_material = material.spec().family == CompositionFamily::Image;
        let texture_fallback = if image_material && previous.is_none() && current.is_none() {
            fallback.as_ref().and_then(|fallback| {
                fallback
                    .background_pixels(surface.as_ref(), false, window, cx)?
                    .ok()
            })
        } else {
            None
        };
        let cache = &atmosphere.read(cx).cover_blur;
        let cover_blur = if image_material
            && settings.cover_blur > 0.
            && window.is_visible()
            && (previous.is_some() || current.is_some() || texture_fallback.is_some())
        {
            Some(cache.begin(window))
        } else {
            cache.clear(window);
            None
        };
        Self {
            material: Some(material),
            settings,
            motion,
            previous,
            current,
            weight,
            surface,
            texture_fallback,
            cover_blur,
            fallback,
        }
    }

    fn images(&self, enabled: bool) -> super::texture_styles::ArtworkBlend {
        super::texture_styles::ArtworkBlend {
            previous: if enabled { self.previous.clone() } else { None },
            current: if enabled {
                self.current
                    .as_ref()
                    .or(self.texture_fallback.as_ref())
                    .cloned()
            } else {
                None
            },
            cover_blur: if enabled {
                self.cover_blur.clone()
            } else {
                None
            },
            weight: self.weight,
        }
    }

    pub(in crate::gui) fn backdrop(&self, theme: &'static Palette) -> Option<Div> {
        let material = self.material?;
        if material.is_texture() {
            return Some(super::texture_styles::backdrop(
                material,
                self.settings,
                theme,
                self.images(material.spec().artwork_root),
                self.motion,
            ));
        }
        let image = (material.spec().artwork_root && material != MaterialPreset::Mirror)
            .then(|| self.surface_image(true))
            .flatten();
        let reflections = (material == MaterialPreset::Mirror)
            .then(|| {
                self.fallback
                    .as_ref()
                    .map(|fallback| {
                        std::array::from_fn(|_| {
                            fallback.background_image(self.surface.clone(), false)
                        })
                    })
                    .or_else(|| {
                        self.surface
                            .as_ref()
                            .map(|source| std::array::from_fn(|_| source.static_image()))
                    })
            })
            .flatten();
        Some(material.backdrop(theme, image, reflections, self.motion))
    }

    fn surface_image(&self, ambient: bool) -> Option<Img> {
        self.fallback
            .as_ref()
            .map(|fallback| fallback.background_image(self.surface.clone(), ambient))
            .or_else(|| {
                self.surface.as_ref().map(|source| {
                    if ambient {
                        source.ambient_image()
                    } else {
                        source.static_image()
                    }
                })
            })
    }

    pub(in crate::gui) fn panel(
        &self,
        panel: Stateful<Div>,
        kind: &str,
        theme: &'static Palette,
        scale: f32,
    ) -> Stateful<Div> {
        let Some(material) = self.material else {
            return panel;
        };
        let playback = matches!(
            PanelKind::from_key(kind),
            Some(PanelKind::Transport | PanelKind::Artwork)
        );
        if material.is_texture() {
            let blur = self.settings.effective_backdrop_blur(scale);
            let panel = if blur > 0. {
                panel.backdrop_blur(px(blur))
            } else {
                panel
            };
            return super::texture_styles::panel(
                material,
                self.settings,
                panel,
                kind,
                theme,
                self.images(playback && material.spec().artwork_playback),
                self.motion,
            );
        }
        let image = (playback && material.spec().artwork_playback)
            .then(|| self.surface_image(true))
            .flatten();
        material.panel(panel, kind, theme, image, self.motion)
    }
}

#[cfg(test)]
mod tests;
