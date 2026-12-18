use gen_lsp_types::LspAny;
use rg_lsp_proto::{EngineConfig, SysrootDiscovery};
use serde_json::json;

use super::utils::LspEngineFixture;

#[tokio::test]
async fn omitted_editor_options_inherit_shared_sources() {
    check_sources(
        Some("registries = ['private']\ndisable = []"),
        json!({}),
        "RegistryExpanded",
        "BundleExpanded",
    )
    .await;
}

#[tokio::test]
async fn editor_registries_replace_shared_registries_and_keep_bundles() {
    check_sources(
        Some("registries = ['missing']"),
        json!({"registries": ["private"]}),
        "RegistryExpanded",
        "BundleExpanded",
    )
    .await;
}

#[tokio::test]
async fn empty_editor_registry_list_clears_shared_registries() {
    check_sources(
        Some("registries = ['private']"),
        json!({"registries": []}),
        "RegistryOriginal",
        "BundleExpanded",
    )
    .await;
}

#[tokio::test]
async fn editor_registries_work_without_shared_configuration() {
    check_sources(
        None,
        json!({"registries": ["private"]}),
        "RegistryExpanded",
        "BundleOriginal",
    )
    .await;
}

#[tokio::test]
async fn editor_can_disable_a_rule_from_a_shared_registry() {
    check_sources(
        Some("registries = ['private']"),
        json!({"disable": [{
            "package": "provider", "source": "path:provider", "version": "1", "kind": "attribute", "export": "observe"
        }]}),
        "RegistryOriginal",
        "BundleExpanded",
    ).await;
}

#[tokio::test]
async fn empty_editor_disable_list_replaces_an_invalid_shared_rule() {
    check_sources(
        Some(
            r#"registries = ['private']
[[proc-macros.disable]]
package = "provider"
source = "path:provider"
version = ""
kind = "attribute"
export = "observe"
"#,
        ),
        json!({"disable": []}),
        "RegistryExpanded",
        "BundleExpanded",
    )
    .await;
}

async fn check_sources(
    shared: Option<&str>,
    editor: LspAny,
    registry_symbol: &str,
    bundle_symbol: &str,
) {
    let sources = include_str!("proc_macro_config.fixture");
    let mut config =
        EngineConfig::from_initialization_options(Some(&json!({"procMacros": editor}))).unwrap();
    config.analysis.sysroot_discovery = SysrootDiscovery::Disabled;
    let fixture = match shared {
        Some(shared) => format!(
            "{sources}\n//- /.rust-glancer/config.toml\n[proc-macros]\nbundles = ['local']\n{shared}\n"
        ),
        None => sources.to_owned(),
    };
    let fixture = LspEngineFixture::initialized_with_engine_config(&fixture, config).await;
    fixture
        .check_workspace_symbols("Registry", &[registry_symbol])
        .await;
    fixture
        .check_workspace_symbols("Bundle", &[bundle_symbol])
        .await;
}
