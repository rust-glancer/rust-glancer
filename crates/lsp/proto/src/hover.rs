use gen_lsp_types::{Command, Hover};
use serde::{Deserialize, Serialize};

/// The client must both display hover actions and handle the navigation command locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum HoverNavigation {
    #[default]
    Disabled,
    Location,
    LocationLink,
}

impl HoverNavigation {
    pub const COMMAND: &str = "rust-analyzer.gotoLocation";

    pub(crate) fn from_lsp_client_capabilities(
        capabilities: &gen_lsp_types::ClientCapabilities,
    ) -> Self {
        let Some(experimental) = &capabilities.experimental else {
            return Self::Disabled;
        };
        if experimental["hoverActions"] != true
            || !experimental["commands"]["commands"]
                .as_array()
                .is_some_and(|commands| {
                    commands.iter().all(|name| name.is_string())
                        && commands.iter().any(|name| name == Self::COMMAND)
                })
        {
            return Self::Disabled;
        }

        // rust-analyzer uses definition link support for the command's single argument.
        if capabilities
            .text_document
            .as_ref()
            .and_then(|document| document.definition.as_ref())
            .is_some_and(|definition| definition.link_support == Some(true))
        {
            Self::LocationLink
        } else {
            Self::Location
        }
    }
}

/// Standard hover with optional rust-analyzer command links.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HoverResult {
    #[serde(flatten)]
    pub hover: Hover,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<HoverActionGroup>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HoverActionGroup {
    pub title: String,
    pub commands: Vec<Command>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::HoverNavigation;
    use crate::ClientCapabilities;

    #[test]
    fn hover_navigation_requires_both_client_capabilities() {
        let commands = json!({"commands": ["other", "rust-analyzer.gotoLocation"]});
        for experimental in [
            json!(null),
            json!({"commands": commands}),
            json!({"hoverActions": true}),
            json!({"hoverActions": false, "commands": commands}),
            json!({"hoverActions": "true", "commands": commands}),
            json!({"hoverActions": true, "commands": ["rust-analyzer.gotoLocation"]}),
            json!({"hoverActions": true, "commands": {"commands": [null, "rust-analyzer.gotoLocation"]}}),
            json!({"hoverActions": true, "commands": {"commands": ["other"]}}),
        ] {
            let client = serde_json::from_value(json!({"experimental": experimental}))
                .expect("experimental capabilities accept arbitrary JSON");
            assert_eq!(
                ClientCapabilities::from_lsp_client_capabilities(&client).hover_navigation,
                HoverNavigation::Disabled
            );
        }

        for (link_support, expected) in [
            (false, HoverNavigation::Location),
            (true, HoverNavigation::LocationLink),
        ] {
            let client = serde_json::from_value(json!({
                "experimental": {"hoverActions": true, "commands": commands},
                "textDocument": {
                    "definition": {"linkSupport": link_support},
                    "typeDefinition": {"linkSupport": !link_support}
                }
            }))
            .expect("valid client capabilities");
            assert_eq!(
                ClientCapabilities::from_lsp_client_capabilities(&client).hover_navigation,
                expected
            );
        }
    }
}
