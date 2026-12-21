//! An offline leaf for the model generation probe. No filesystem, HTTP or workers.

use super::{
    Component,
    bindings::{
        exports::fleet::providers::workspaces::Guest,
        fleet::providers::{
            configuration, credentials,
            types::{
                CapturedOutput, Workspace, WorkspaceActor, WorkspaceCommand, WorkspaceContext,
                WorkspaceExit, WorkspaceOutput, WorkspaceTarget, WorkspaceWrite, WorkspacesError,
                WorkspacesErrorKind,
            },
            workspace_access,
        },
    },
};
use serde_json::{Value, json};

async fn check(context: &WorkspaceContext) -> Result<(), WorkspacesError> {
    assert!(matches!(context.target, WorkspaceTarget::Private(_)));
    assert!(matches!(context.actor, WorkspaceActor::Provider(_)));
    assert_eq!(context.workspace.config, "{}");
    assert!(workspace_access::open().await.is_err());
    assert!(credentials::get("unrelated".into()).await.is_err());
    let key = credentials::get("account".into())
        .await
        .map_err(|message| WorkspacesError {
            kind: WorkspacesErrorKind::Other,
            message,
        })?;
    assert!(matches!(key, Some(credentials::Credential::ApiKey(_))));
    Ok(())
}

impl Guest for Component {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn get(name: String) -> Result<Option<Workspace>, WorkspacesError> {
        let config: Value =
            serde_json::from_str(&configuration::get()).expect("configuration is JSON");
        Ok(
            (name == "default" && config.get("account") == Some(&Value::Bool(true))).then(|| {
                Workspace {
                    name,
                    extensions: json!({"fleet.private-connection": "account"}).to_string(),
                }
            }),
        )
    }

    async fn open(context: WorkspaceContext) -> Result<(), WorkspacesError> {
        check(&context).await
    }

    async fn release(context: WorkspaceContext) -> Result<(), WorkspacesError> {
        check(&context).await?;
        let config: Value =
            serde_json::from_str(&configuration::get()).expect("configuration is JSON");
        if config.get("fail_release") == Some(&Value::Bool(true)) {
            return Err(WorkspacesError {
                kind: WorkspacesErrorKind::Other,
                message: "fixture unavailable".into(),
            });
        }
        Ok(())
    }

    async fn read(
        context: WorkspaceContext,
        path: String,
        _: u64,
    ) -> Result<Vec<u8>, WorkspacesError> {
        check(&context).await?;
        assert_eq!(path, "state");
        Ok(b"ok".to_vec())
    }

    async fn write(context: WorkspaceContext, file: WorkspaceWrite) -> Result<(), WorkspacesError> {
        check(&context).await?;
        assert_eq!(file.path, "state");
        assert_eq!(file.content, b"ok");
        Ok(())
    }

    async fn exec(
        context: WorkspaceContext,
        _: bool,
        command: WorkspaceCommand,
    ) -> Result<WorkspaceOutput, WorkspacesError> {
        check(&context).await?;
        assert_eq!(command.program, "fixture");
        let empty = || CapturedOutput {
            head: Vec::new(),
            omitted: 0,
            tail: Vec::new(),
        };
        Ok(WorkspaceOutput {
            exit: WorkspaceExit::Code(0),
            stdout: empty(),
            stderr: empty(),
        })
    }

    async fn cancel(context: WorkspaceContext, _: String) -> Result<(), WorkspacesError> {
        check(&context).await
    }
}
