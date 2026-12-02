//! Embedded startup-only Fluent presentation resources.
use fluent_bundle::{FluentArgs, FluentResource, FluentValue, concurrent::FluentBundle};
use rivu_protocol::model::PlaybackStatus;
use std::collections::HashMap;

use rivu_format::config::PRESENTATION_LANGUAGES;

macro_rules! catalogs {
    ($($tag:literal),+ $(,)?) => {
        fn resources(tag: &str) -> Option<[&'static str; 3]> {
            macro_rules! file {
                ($locale:literal, $name:literal) => { include_str!(concat!("../data/locales/", $locale, "/", $name, ".ftl")) };
            }
            match tag {
                $( $tag => Some([
                    concat!(file!($tag, "core"), "\n", file!($tag, "gui-shell"), "\n", file!($tag, "gui-settings"), "\n", file!($tag, "gui-library"), "\n", file!($tag, "terminal")),
                    file!($tag, "core"),
                    concat!(file!($tag, "core"), "\n", file!($tag, "gui-shell"), "\n", file!($tag, "gui-library"), "\n", file!($tag, "terminal")),
                ]), )+
                _ => None,
            }
        }
    };
}

catalogs!("en", "zh", "ja", "ko", "es", "fr");

pub use rivu_format::config::normalize_language;

fn environment_language<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> &'static str {
    let value = values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .unwrap_or("en");
    let tag = value
        .split(['.', '@'])
        .next()
        .unwrap_or("")
        .replace('_', "-")
        .to_ascii_lowercase();
    if tag == "zh"
        || tag == "zh-cn"
        || tag == "zh-sg"
        || tag == "zh-hans"
        || tag.starts_with("zh-hans-")
    {
        "zh"
    } else {
        let base = tag.split('-').next().unwrap_or_default();
        PRESENTATION_LANGUAGES
            .iter()
            .find_map(|&(supported, _)| {
                (supported == base && supported != "zh").then_some(supported)
            })
            .unwrap_or("en")
    }
}

/// A presentation owner's immutable startup language. Fixed messages are resolved
/// once; render loops borrow them without formatting or allocating.
pub struct Localizer {
    language: &'static str,
    bundle: FluentBundle<FluentResource>,
    fixed: HashMap<String, String>,
}

impl Localizer {
    /// GUI resources, including the keyboard labels shared with the terminal.
    pub fn new(language: &str) -> Self {
        Self::for_resources(language, 0)
    }

    /// CLI help, control-command output, and headless-core startup messages only.
    pub fn for_cli(language: &str) -> Self {
        Self::for_resources(language, 1)
    }

    /// Terminal and shared shell/library labels, without GUI settings resources.
    pub fn for_terminal(language: &str) -> Self {
        Self::for_resources(language, 2)
    }

    fn for_resources(language: &str, surface: usize) -> Self {
        let language = normalize_language(language);
        let language = if language == "auto" {
            let values = ["LC_ALL", "LC_MESSAGES", "LANG"].map(|key| std::env::var(key).ok());
            environment_language(values.iter().map(|value| value.as_deref()))
        } else {
            PRESENTATION_LANGUAGES
                .iter()
                .find_map(|&(tag, _)| (tag == language).then_some(tag))
                .unwrap_or("en")
        };
        let english = resources("en").expect("English resources")[surface];
        let translated = (language != "en")
            .then(|| resources(language).expect("supported language resources")[surface]);
        Self::with_resources(language, english, translated)
    }

    fn with_resources(language: &'static str, english: &str, translated: Option<&str>) -> Self {
        let resource = FluentResource::try_new(english.to_owned())
            .unwrap_or_else(|(_, errors)| panic!("invalid embedded Fluent resource: {errors:?}"));
        let ids = resource
            .entries()
            .filter_map(|entry| match entry {
                fluent_syntax::ast::Entry::Message(message) => Some(message.id.name.to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut bundle =
            FluentBundle::new_concurrent(vec![language.parse().expect("supported language tag")]);
        bundle
            .add_resource(resource)
            .expect("unique embedded Fluent message IDs");
        if let Some(source) = translated {
            let translated =
                FluentResource::try_new(source.to_owned()).unwrap_or_else(|(_, errors)| {
                    panic!("invalid embedded Fluent resource: {errors:?}")
                });
            bundle.add_resource_overriding(translated);
        }
        let mut fixed = HashMap::new();
        for entry in ids {
            let message = bundle.get_message(&entry).expect("embedded message");
            if let Some(pattern) = message.value() {
                let mut errors = Vec::new();
                let value = bundle.format_pattern(pattern, None, &mut errors);
                if errors.is_empty() {
                    fixed.insert(entry, value.into_owned());
                }
            }
        }
        Self {
            language,
            bundle,
            fixed,
        }
    }

    pub fn language(&self) -> &'static str {
        self.language
    }

    /// Fixed startup messages for presentation-specific immutable string caches.
    pub fn fixed_texts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.fixed
            .iter()
            .map(|(id, text)| (id.as_str(), text.as_str()))
    }

    /// Look up an optional fixed message without copying the presentation cache.
    pub fn get_text(&self, id: &str) -> Option<&str> {
        self.fixed.get(id).map(String::as_str)
    }

    /// Borrow a fixed message. Unknown IDs and dynamic messages are programming errors.
    pub fn text(&self, id: &str) -> &str {
        self.get_text(id)
            .unwrap_or_else(|| panic!("unknown or dynamic Fluent text ID: {id}"))
    }

    pub fn playback_status(&self, status: PlaybackStatus) -> &str {
        self.text(match status {
            PlaybackStatus::Stopped => "core-stopped",
            PlaybackStatus::Playing => "core-playing",
            PlaybackStatus::Paused => "core-paused",
        })
    }

    /// Format named arguments. Missing/incorrect arguments are programming errors,
    /// never silently replaced with an untranslated message or raw Fluent syntax.
    pub fn format(&self, id: &str, args: &[(&str, FluentValue<'_>)]) -> String {
        let message = self
            .bundle
            .get_message(id)
            .unwrap_or_else(|| panic!("unknown Fluent ID: {id}"));
        let pattern = message.value().expect("Fluent message must have a value");
        let mut named = FluentArgs::with_capacity(args.len());
        for (name, value) in args {
            named.set(*name, value.clone());
        }
        let mut errors = Vec::new();
        let text = self
            .bundle
            .format_pattern(pattern, Some(&named), &mut errors);
        assert!(
            errors.is_empty(),
            "invalid arguments for Fluent ID {id}: {errors:?}"
        );
        text.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluent_syntax::ast::{self, Entry, Expression, InlineExpression, PatternElement};
    use std::collections::{BTreeMap, BTreeSet};

    fn variables(pattern: &ast::Pattern<&str>, names: &mut BTreeSet<String>) {
        for element in &pattern.elements {
            if let PatternElement::Placeable { expression } = element {
                match expression {
                    Expression::Inline(InlineExpression::VariableReference { id }) => {
                        names.insert(id.name.to_owned());
                    }
                    Expression::Select { selector, variants } => {
                        if let InlineExpression::VariableReference { id } = selector {
                            names.insert(id.name.to_owned());
                        }
                        for variant in variants {
                            variables(&variant.value, names);
                        }
                    }
                    Expression::Inline(InlineExpression::Placeable { expression }) => {
                        if let Expression::Inline(InlineExpression::VariableReference { id }) =
                            expression.as_ref()
                        {
                            names.insert(id.name.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn signatures(source: &str) -> BTreeMap<String, BTreeSet<String>> {
        let resource = fluent_syntax::parser::parse(source).expect("valid Fluent syntax");
        let mut result = BTreeMap::new();
        for entry in resource.body {
            if let Entry::Message(message) = entry {
                assert!(
                    message.attributes.is_empty(),
                    "use named messages, not hidden attributes"
                );
                let mut names = BTreeSet::new();
                variables(&message.value.expect("message value"), &mut names);
                assert!(
                    result.insert(message.id.name.to_owned(), names).is_none(),
                    "duplicate message ID"
                );
            }
        }
        result
    }

    #[test]
    fn language_normalization_and_environment_precedence_are_deterministic() {
        assert_eq!(normalize_language("ZH_cn"), "zh");
        assert_eq!(normalize_language("EN_us"), "en");
        assert_eq!(normalize_language("AUTO"), "auto");
        assert_eq!(normalize_language("fr-FR"), "fr-FR");
        assert_eq!(
            environment_language([Some(""), Some("zh_CN.UTF-8"), Some("en_US")]),
            "zh"
        );
        assert_eq!(environment_language([Some("C"), Some("zh_CN"), None]), "en");
        assert_eq!(
            environment_language([None, None, Some("zh-Hans@variant")]),
            "zh"
        );
        for tag in ["zh-TW", "zh-HK", "zh-MO", "zh-Hant", "zh-Hant-CN"] {
            assert_eq!(environment_language([Some(tag)]), "en");
        }
        for (tag, expected) in [
            ("ja_JP.UTF-8", "ja"),
            ("ko_KR", "ko"),
            ("es_MX", "es"),
            ("fr_CA", "fr"),
        ] {
            assert_eq!(environment_language([Some(tag)]), expected);
        }
        assert_eq!(environment_language([None, None, None]), "en");
        assert_eq!(Localizer::new("unsupported").language(), "en");
        assert_eq!(Localizer::for_cli("unsupported").language(), "en");
        assert_eq!(Localizer::for_terminal("unsupported").language(), "en");
    }

    #[test]
    fn embedded_catalogs_are_complete_and_format_without_errors() {
        for (surface, constructor) in [
            Localizer::new as fn(&str) -> Localizer,
            Localizer::for_cli,
            Localizer::for_terminal,
        ]
        .into_iter()
        .enumerate()
        {
            let english = signatures(resources("en").unwrap()[surface]);
            for (language, _) in PRESENTATION_LANGUAGES {
                assert_eq!(
                    english,
                    signatures(resources(language).unwrap()[surface]),
                    "{language}: message IDs and arguments must match English"
                );
                let localizer = constructor(language);
                assert_eq!(localizer.language(), language);
                for (id, names) in &english {
                    let args = names
                        .iter()
                        .map(|name| (name.as_str(), FluentValue::from(2)))
                        .collect::<Vec<_>>();
                    let rendered = localizer.format(id, &args);
                    if names.is_empty() {
                        assert_eq!(localizer.text(id), rendered);
                    }
                }
            }
        }
    }

    #[test]
    fn presentation_owners_keep_independent_languages() {
        let gui = Localizer::new("zh");
        let cli = Localizer::for_cli("en");
        let terminal = Localizer::for_terminal("en");
        assert_eq!(gui.language(), "zh");
        assert_eq!(cli.language(), "en");
        assert_eq!(terminal.language(), "en");
        assert_ne!(gui.text("playback-play"), cli.text("playback-play"));
    }

    #[test]
    #[should_panic(expected = "invalid arguments for Fluent ID dynamic")]
    fn missing_named_arguments_are_not_silently_accepted() {
        Localizer::with_resources("en", "dynamic = Hello { $name }\n", None).format("dynamic", &[]);
    }

    #[test]
    fn named_arguments_preserve_user_text() {
        let localizer = Localizer::with_resources("zh", "value = { $path }\n", None);
        let path = "My 音乐/{name}";
        assert_eq!(localizer.format("value", &[("path", path.into())]), path);
    }

    #[test]
    fn missing_translation_uses_english_per_message() {
        let localizer = Localizer::with_resources(
            "zh",
            "fixed = English\ndynamic = Hello { $name }\n",
            Some("fixed = 中文\n"),
        );
        assert_eq!(localizer.text("fixed"), "中文");
        assert_eq!(
            localizer.format("dynamic", &[("name", "Ada".into())]),
            "Hello \u{2068}Ada\u{2069}"
        );
    }
}
