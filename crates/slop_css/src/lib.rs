//! CSS for SlopBrowse: tokenizer and parser (CSS Syntax Level 3, with CSS
//! Nesting flattened), selectors (a practical subset of Selectors Level 4,
//! including `:has()`, `:scope` and `@namespace` prefixes), media queries and
//! `@supports`. `@scope` is resolved into ordinary style rules; `@container`
//! queries are kept for `slop_style`. `@import` and `@font-face` are parsed;
//! fetching is the caller's job.

pub mod media;
pub mod parser;
pub mod selector;
pub mod tokenizer;
pub mod validity;

pub use media::MediaEnv;
pub use parser::{ComponentValue, Declaration, FontFeatureValuesRule, Rule, StyleRule, Stylesheet, parse_declarations, parse_property_declarations, parse_stylesheet, supports_property, supports_text};
pub use selector::{AncestorFilter, Namespaces, Selector, matches, matches_in_scope, matches_pseudo, matches_with_filter};
pub use tokenizer::{Token, tokenize};
