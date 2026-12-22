//! Which CSS framework the site's pages load. Chosen at runtime with
//! `party-time css set`, saved in the `settings` table.
//!
//! Classless frameworks style plain HTML on their own. Frameworks that need
//! classes (chota, NES.css) list them per *role*; templates write
//! `class="{{ cls.card }}"` and so on, which renders empty for classless
//! frameworks, leaving their markup exactly as it would be without roles.
//!
//! Roles used by the templates:
//! - `body`: on `<body>`
//! - `container`: a wrapper around the whole page, only emitted when set
//!   (Pico's classless build breaks if one is always present)
//! - `nav`, `nav_left`: the event page's back-link nav (`nav_left` adds a
//!   wrapper div inside the nav, only when set)
//! - `card`: event cards and the event page's main article
//! - `button`: form submit buttons
//! - `button_secondary`: the "show older events" button
//! - `radio`, `checkbox`, `textarea`: form controls
//! - `muted`: secondary text such as comment timestamps
//!
//! Dark mode is a per-visitor toggle (Auto / Light / Dark), handled by the
//! theme script in base.html. Each preset says how its framework switches:
//! - `html_attrs`: attributes on `<html>`. Every preset sets `data-fw`, which
//!   public/css/style.css uses for frameworks it supplies colours for. The
//!   script reads `data-light-class` / `data-dark-class` (classes to add to
//!   `<html>` when a mode is forced), `data-dark-selector` /
//!   `data-dark-toggle` (a class to toggle on matching elements in dark) and
//!   `data-effective-attr` (an attribute on `<html>` to set to the mode
//!   showing, "light" or "dark": classless.css's `color-scheme`).
//! - `variants`: separate light and dark stylesheets to swap between, and
//!   whether the main stylesheet already follows the system by itself.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Used until `css set` picks something else.
pub const DEFAULT: &str = "simple";

pub struct Preset {
    pub name: &'static str,
    pub url: &'static str,
    /// Stylesheets to load before `url`, e.g. a reset it's built on.
    pub first: &'static [&'static str],
    /// More stylesheets to load after `url`, e.g. web fonts.
    pub extra: &'static [&'static str],
    /// Role -> classes; empty for classless frameworks.
    pub classes: &'static [(&'static str, &'static str)],
    /// Attributes for `<html>`, for dark mode (see the module docs).
    pub html_attrs: &'static [(&'static str, &'static str)],
    /// Light and dark stylesheets to swap `url` for when the visitor picks
    /// a mode.
    pub variants: Option<Variants>,
}

pub struct Variants {
    pub light: &'static str,
    pub dark: &'static str,
    /// `url` follows the system setting itself, so "Auto" keeps it; when
    /// false, the script picks `light` or `dark` from the system setting.
    pub auto_native: bool,
}

const CLASSLESS: &[(&str, &str)] = &[];

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "simple",
        url: "https://cdn.simplecss.org/simple.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "simple")],
        variants: None,
    },
    Preset {
        name: "pico",
        url: "https://cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.classless.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "pico")],
        variants: None,
    },
    Preset {
        name: "water",
        url: "https://cdn.jsdelivr.net/npm/water.css@2/out/water.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "water")],
        variants: Some(Variants {
            light: "https://cdn.jsdelivr.net/npm/water.css@2/out/light.css",
            dark: "https://cdn.jsdelivr.net/npm/water.css@2/out/dark.css",
            auto_native: true,
        }),
    },
    Preset {
        name: "new",
        url: "https://cdn.jsdelivr.net/npm/@exampledev/new.css@1/new.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "new")],
        variants: None,
    },
    Preset {
        name: "sakura",
        url: "https://cdn.jsdelivr.net/npm/sakura.css@1/css/sakura.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "sakura")],
        variants: Some(Variants {
            light: "https://cdn.jsdelivr.net/npm/sakura.css@1/css/sakura.css",
            dark: "https://cdn.jsdelivr.net/npm/sakura.css@1/css/sakura-dark.css",
            auto_native: false,
        }),
    },
    Preset {
        name: "mvp",
        url: "https://unpkg.com/mvp.css@1/mvp.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "mvp"), ("color-mode", "user")],
        variants: None,
    },
    Preset {
        name: "holiday",
        url: "https://cdn.jsdelivr.net/npm/holiday.css@0.11/dist/holiday.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[
            ("data-fw", "holiday"),
            ("data-light-class", "holiday-css-light"),
            ("data-dark-class", "holiday-css-dark"),
        ],
        variants: None,
    },
    Preset {
        name: "chota",
        url: "https://unpkg.com/chota@0.9.2/dist/chota.min.css",
        first: &[],
        extra: &[],
        classes: &[
            ("container", "container"),
            ("nav", "nav"),
            ("nav_left", "nav-left"),
            ("card", "card"),
            ("button", "button primary"),
            ("button_secondary", "button outline"),
            ("muted", "text-grey"),
        ],
        html_attrs: &[("data-fw", "chota")],
        variants: None,
    },
    Preset {
        name: "nes",
        url: "https://unpkg.com/nes.css@2.3.0/css/nes.min.css",
        first: &[],
        // NES.css expects this pixel font but doesn't bundle it.
        extra: &["https://fonts.googleapis.com/css2?family=Press+Start+2P&display=swap"],
        classes: &[
            ("body", "nes-theme"),
            ("container", "site-container"),
            ("card", "nes-container is-rounded"),
            ("button", "nes-btn is-primary"),
            ("button_secondary", "nes-btn"),
            ("radio", "nes-radio"),
            ("checkbox", "nes-checkbox"),
            ("textarea", "nes-textarea"),
            ("muted", "nes-text is-disabled"),
        ],
        html_attrs: &[
            ("data-fw", "nes"),
            (
                "data-dark-selector",
                ".nes-container, .nes-radio, .nes-checkbox, .nes-textarea",
            ),
            ("data-dark-toggle", "is-dark"),
        ],
        variants: None,
    },
    // From https://github.com/FreeMasen/party-time/issues/2. Projects with
    // no npm release are pinned to a commit through jsDelivr's GitHub CDN.
    Preset {
        name: "classless",
        url: "https://cdn.jsdelivr.net/gh/digitallytailored/classless@0581f644539735afcaad9f0b7e48b72539a027ae/classless.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        // Dark when <html color-scheme="dark">; it doesn't follow the system
        // by itself, so the theme script always sets it.
        html_attrs: &[
            ("data-fw", "classless"),
            ("data-effective-attr", "color-scheme"),
        ],
        variants: None,
    },
    Preset {
        name: "spcss",
        url: "https://cdn.jsdelivr.net/npm/spcss@0.9.0/sp.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "spcss")],
        variants: None,
    },
    Preset {
        name: "sumi",
        url: "https://cdn.jsdelivr.net/gh/vladocar/Sumi.css@0a9d1b0dae01d18eee58b76e255e32a7c8bb8fdf/sumi.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        // Follows the system, and <html data-theme> forces a mode: the
        // theme script's own attribute.
        html_attrs: &[("data-fw", "sumi")],
        variants: None,
    },
    Preset {
        name: "bahunya",
        url: "https://cdn.jsdelivr.net/gh/kimeiga/bahunya@4c92348f5648b8ad9d7d884681fe4745b6457432/dist/bahunya.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        // Dark unless <html data-theme="light">; style.css adds light for
        // Auto on a light system.
        html_attrs: &[("data-fw", "bahunya")],
        variants: None,
    },
    Preset {
        name: "magick",
        url: "https://unpkg.com/magick.css@1.0.6/magick.min.css",
        // magick.css is built on normalize.css and recommends loading it first.
        first: &["https://unpkg.com/normalize.css@8.0.1/normalize.css"],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "magick")],
        variants: None,
    },
    Preset {
        name: "axist",
        url: "https://unpkg.com/axist@1.0.1/dist/axist.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "axist")],
        variants: None,
    },
    Preset {
        name: "mercury",
        url: "https://cdn.jsdelivr.net/gh/wmeredith/MercuryCSS@173e9533dcde7a67dbc7d1289281ef27569cb9ef/dist/mercury.min.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "mercury")],
        variants: None,
    },
    Preset {
        name: "fieber",
        url: "https://cdn.jsdelivr.net/gh/zichy/fieber@298f09ca6d6ef9039570e9426c3827008613be26/fieber.css",
        first: &[],
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "fieber")],
        variants: None,
    },
];

/// The current choice: what was asked for (a preset name or URL), the
/// stylesheets it loads, its role classes, and the attributes the theme
/// script needs on `<html>` and on the framework's `<link>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CssChoice {
    pub spec: String,
    pub url: String,
    #[serde(default)]
    pub first: Vec<String>,
    #[serde(default)]
    pub extra: Vec<String>,
    #[serde(default)]
    pub classes: BTreeMap<String, String>,
    #[serde(default)]
    pub html_attrs: BTreeMap<String, String>,
    #[serde(default)]
    pub link_attrs: BTreeMap<String, String>,
}

fn owned_pairs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

impl CssChoice {
    /// A preset name, or a stylesheet URL used as-is (an absolute
    /// `http(s)://` URL, or a path on this site such as `/css/my.css`).
    /// URLs are treated as classless, and dark mode is up to them.
    pub fn new(spec: &str) -> anyhow::Result<Self> {
        let spec = spec.trim();
        if let Some(p) = PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(spec)) {
            let link_attrs = match &p.variants {
                Some(v) => owned_pairs(&[
                    ("data-auto", p.url),
                    ("data-light", v.light),
                    ("data-dark", v.dark),
                    (
                        "data-auto-native",
                        if v.auto_native { "true" } else { "false" },
                    ),
                ]),
                None => BTreeMap::new(),
            };
            return Ok(Self {
                spec: p.name.to_string(),
                url: p.url.to_string(),
                first: p.first.iter().map(|u| u.to_string()).collect(),
                extra: p.extra.iter().map(|u| u.to_string()).collect(),
                classes: owned_pairs(p.classes),
                html_attrs: owned_pairs(p.html_attrs),
                link_attrs,
            });
        }
        if spec.starts_with("https://") || spec.starts_with("http://") || spec.starts_with('/') {
            return Ok(Self {
                spec: spec.to_string(),
                url: spec.to_string(),
                first: Vec::new(),
                extra: Vec::new(),
                classes: BTreeMap::new(),
                html_attrs: owned_pairs(&[("data-fw", "custom")]),
                link_attrs: BTreeMap::new(),
            });
        }
        let names: Vec<&str> = PRESETS.iter().map(|p| p.name).collect();
        anyhow::bail!(
            "unknown CSS framework {spec:?}; use one of {} or a stylesheet URL",
            names.join(", ")
        )
    }

    pub fn default_choice() -> Self {
        Self::new(DEFAULT).expect("the default CSS preset exists")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_loads_and_is_pinned() {
        let mut names = std::collections::HashSet::new();
        for p in PRESETS {
            assert!(names.insert(p.name), "{} is listed twice", p.name);
            let choice = CssChoice::new(p.name).unwrap();
            assert_eq!(
                choice.html_attrs.get("data-fw").map(String::as_str),
                Some(p.name)
            );
            let variants = p.variants.iter().flat_map(|v| [v.light, v.dark]);
            for url in p
                .first
                .iter()
                .copied()
                .chain([p.url])
                .chain(p.extra.iter().copied())
                .chain(variants)
            {
                // A package CDN without a version serves whatever is newest,
                // which can change the site's look on its own.
                if url.contains("cdn.jsdelivr.net/") || url.contains("unpkg.com/") {
                    assert!(
                        url.contains('@'),
                        "{}: {url} isn't pinned to a version",
                        p.name
                    );
                }
            }
        }
        assert!(CssChoice::new(DEFAULT).is_ok());
        assert!(
            CssChoice::new("MAGICK").is_ok(),
            "names match case-insensitively"
        );
    }
}
