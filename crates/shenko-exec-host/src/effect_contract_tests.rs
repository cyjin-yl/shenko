use crate::browser::BrowserProvider;
use crate::browser::handlers::{
    BrowserActionHandler, BrowserControlHandler, BrowserIdentityHandler, BrowserPageHandler,
    BrowserSessionHandler,
};
use crate::computer_use::{
    ComputerUseBackend, ComputerUseCapabilitiesHandler, ComputerUseInputHandler,
    ComputerUseLeaseHandler, ComputerUseObserveHandler, ComputerUseSessionHandler,
    ComputerUseVmHandler,
};
use crate::contact_task::NapCatContactsHandler;
use crate::memory_task::MemoryHandler;
use crate::message_filter_task::MessageFilterHandler;
use crate::node_capabilities_task::NodeCapabilitiesHandler;
use crate::node_selection_task::NodeSelectionHandler;
use crate::person_task::PersonDirectoryHandler;
use crate::research_task::{ResearchBankHandler, ResearchCandidateHandler, ResearchResetHandler};
use crate::retention_task::RetentionApplyHandler;
use shenko_channel_napcat::{NapCatClient, NapCatConfig};
use shenko_kernel::task::{NativeTaskHandler, validated_effect_contracts};
use shenko_node::Node;
use shenko_store::Store;
use shenko_types::effect::ResourceAccess;
use shenko_types::ids::EntityId;
use std::sync::Arc;

fn assert_contract(
    handler: &dyn NativeTaskHandler,
    operation_name: &str,
    external_effect: Option<&str>,
) -> anyhow::Result<()> {
    let descriptor = handler.descriptor()?;
    let contracts = validated_effect_contracts(handler)?;
    assert_eq!(contracts.len(), 1, "{operation_name}");
    let contract = &contracts[0];
    assert_eq!(contract.operation_name, operation_name);
    assert_eq!(contract.plugin_id, descriptor.implementation_ref.plugin_id);
    assert_eq!(contract.implementation, descriptor.implementation());
    assert_eq!(contract.operation_version, descriptor.definition_version);
    assert!(!contract.resource_scope.is_empty(), "{operation_name}");
    assert!(!contract.lifecycle.on_crash.is_empty(), "{operation_name}");
    match external_effect {
        Some(kind) => assert!(
            contract
                .external_effects
                .iter()
                .any(|effect| effect.kind == kind),
            "{operation_name} must disclose {kind}"
        ),
        None => assert!(
            contract.external_effects.is_empty(),
            "{operation_name} must not invent an external effect"
        ),
    }
    Ok(())
}

#[test]
fn computer_use_contracts_match_the_real_provider_boundaries() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("shenko-effect-contracts-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let backend = Arc::new(ComputerUseBackend::new(store));
    assert_contract(
        &ComputerUseCapabilitiesHandler::new(backend.clone()),
        "computer.use.capabilities",
        None,
    )?;
    assert_contract(
        &ComputerUseVmHandler::new(backend.clone()),
        "computer.use.vm",
        Some("vm_lifecycle"),
    )?;
    assert_contract(
        &ComputerUseSessionHandler::new(backend.clone()),
        "computer.use.session",
        Some("desktop_session_lifecycle"),
    )?;
    assert_contract(
        &ComputerUseObserveHandler::new(backend.clone()),
        "computer.use.observe",
        None,
    )?;
    assert_contract(
        &ComputerUseLeaseHandler::new(backend.clone()),
        "computer.use.lease",
        Some("desktop_writer_epoch"),
    )?;
    assert_contract(
        &ComputerUseInputHandler::new(backend),
        "computer.use.input",
        Some("desktop_input"),
    )?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn browser_contracts_match_the_real_engine_boundaries() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("shenko-effect-contracts-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let provider = Arc::new(BrowserProvider::new(store, dir.join("browser")));
    assert_contract(
        &BrowserSessionHandler::new(provider.clone()),
        "browser.session",
        Some("browser_session"),
    )?;
    assert_contract(
        &BrowserPageHandler::new(provider.clone()),
        "browser.page",
        Some("browser_navigation"),
    )?;
    assert_contract(
        &BrowserActionHandler::new(provider.clone()),
        "browser.action",
        Some("browser_page_action"),
    )?;
    assert_contract(
        &BrowserControlHandler::new(provider.clone()),
        "browser.control",
        Some("browser_writer_epoch"),
    )?;
    assert_contract(
        &BrowserIdentityHandler::new(provider),
        "browser.identity",
        Some("browser_identity_state"),
    )?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn local_state_contracts_distinguish_reads_from_idempotent_writes() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("shenko-effect-contracts-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    assert_contract(&MemoryHandler::new(store.clone()), "memory.query.v1", None)?;
    assert_contract(
        &PersonDirectoryHandler::new(store.clone()),
        "person.directory.v1",
        None,
    )?;
    assert_contract(
        &RetentionApplyHandler::new(store.clone()),
        "retention.apply.v1",
        Some("archive_move"),
    )?;
    assert_contract(
        &MessageFilterHandler::new(store.clone()),
        "message.filter.v1",
        Some("message_filter_state"),
    )?;
    assert_contract(
        &ResearchResetHandler::new(store.clone()),
        "research.reset.v1",
        None,
    )?;
    assert_contract(
        &ResearchCandidateHandler::new(store.clone()),
        "research.candidate.v1",
        None,
    )?;
    assert_contract(
        &ResearchBankHandler::new(store.clone()),
        "research.bank.v1",
        None,
    )?;
    let memory = MemoryHandler::new(store.clone());
    let memory_contract = validated_effect_contracts(&memory)?.remove(0);
    assert!(
        memory_contract
            .resource_scope
            .iter()
            .all(|resource| resource.access == ResourceAccess::Read)
    );
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn contact_and_node_contracts_keep_reads_and_local_records_separate() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("shenko-effect-contracts-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let (client, _events, _actions) = NapCatClient::new(NapCatConfig::default());
    assert_contract(
        &NapCatContactsHandler::new(store.clone(), Arc::new(client)),
        "napcat.contacts.v1",
        Some("remote_read_request"),
    )?;
    let node = Node::open(&dir.join("node"))?;
    assert_contract(
        &NodeCapabilitiesHandler::new(store, node),
        "node.capabilities.query.v1",
        None,
    )?;
    let node = Node::open(&dir.join("node-selection"))?;
    let store = Arc::new(Store::open(
        dir.join("selection.db"),
        dir.join("selection-cas"),
    )?);
    assert_contract(
        &NodeSelectionHandler::new(store, node),
        "node.selection.record.v1",
        None,
    )?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
