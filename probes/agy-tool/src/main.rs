mod delegate;
mod fixture;
#[path = "../../../fleet/src/plugin_tool_access.rs"]
mod plugin_tool_access;

use fleet_core::{ClientStore as _, Error as _, Recovery, RuntimeStore as _, ToolResult};
use fleet_kit::{ToolAccess, ToolAccessErrorKind};
use plugin_tool_access::PluginToolAccessError;
use std::{sync::Arc, time::Duration};

type Failure = Box<dyn std::error::Error>;
type AccessError = PluginToolAccessError<fixture::Offline>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let case = std::env::args().nth(1).unwrap();
    let tools = Arc::new(fixture::Warehouse {
        case: case.clone(),
        ..Default::default()
    });
    let task = match case.as_str() {
        "chain" | "retry" | "conflict" => "Check gasket availability for the east depot.",
        "lookup" => "- Check gasket availability for the east depot (SKU-842).",
        _ => "Check gasket availability for the east depot (SKU-842).",
    };
    let profile = match case.as_str() {
        "deny" => delegate::Profile::DenyStock,
        "no-guide" => delegate::Profile::NoGuide,
        _ => delegate::Profile::Inventory,
    };
    let (store, access) = fixture::prepare(&tools, task).await;
    let attempt = || {
        tokio::time::timeout(
            Duration::from_secs(12),
            delegate::execute(&access, task, profile),
        )
    };
    let output = match case.as_str() {
        "retry" | "conflict" | "corrected" => {
            let error = attempt()
                .await?
                .unwrap_err()
                .downcast::<AccessError>()
                .unwrap();
            assert_eq!(error.recovery(), Recovery::Unknown);
            assert!(matches!(*error, AccessError::ExecuteTool { .. }));
            assert!(store.prepare_tool_call(1.into(), &"drive".into()).await?);
            println!("  retry outer call after {error}");
            let result = attempt().await?;
            let calls = tools.executions.lock().unwrap();
            if case == "conflict" {
                let error = result.unwrap_err().downcast::<AccessError>().unwrap();
                assert_eq!(error.kind(), ToolAccessErrorKind::Conflict);
                assert_eq!(calls.len(), 2);
                println!("  changed retry rejected: {error}");
                return Ok(());
            }
            let failed = if case == "corrected" { 0 } else { 1 };
            assert_eq!(calls.len(), failed + 2);
            assert_eq!(calls[failed + 1], (calls[failed].0.clone(), true));
            result?
        }
        "interrupt" => {
            tokio::select! {
                result = attempt() => panic!("delegate ended before interrupt: {result:?}"),
                () = tools.blocked.notified() => {}
            }
            store
                .interrupt_tool_calls("stop", 1.into(), &["drive".into()])
                .await?;
            access.interrupt().await?;
            let calls = tools.executions.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(*tools.interrupted.lock().unwrap(), [calls[0].0.clone()]);
            fleet_core::ToolOutput {
                is_error: true,
                ..fixture::text("Delegation interrupted")
            }
        }
        "limit" => {
            let error = attempt().await?.unwrap_err();
            assert_eq!(error.to_string(), "MCP call limit");
            let calls = tools.executions.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_ne!(calls[0].0, calls[1].0);
            return Ok(());
        }
        _ => {
            let output = attempt().await??;
            let count = match case.as_str() {
                "chain" => 2,
                "lookup" | "tool-error" => 1,
                "deny" | "invalid" | "no-guide" => 0,
                _ => panic!("unknown case"),
            };
            assert_eq!(tools.executions.lock().unwrap().len(), count);
            output
        }
    };
    let expected = match case.as_str() {
        "lookup" | "chain" | "retry" | "corrected" => "East depot has 17 gaskets.",
        "interrupt" => "Delegation interrupted",
        _ => "Could not confirm availability.",
    };
    assert_eq!(output.content, fixture::text(expected).content);
    assert_eq!(output.is_error, case == "interrupt");
    let result = ToolResult {
        call_id: "drive".into(),
        output,
    };
    store.append_tool_result(1.into(), &result).await?;
    println!("  stored {result:?}");
    assert_eq!(
        access.list().await.unwrap_err().kind(),
        ToolAccessErrorKind::ScopeClosed
    );
    Ok(())
}
