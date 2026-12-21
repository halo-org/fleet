//! Shared capabilities for [`fleet_core`].

#![no_std]

extern crate alloc;

mod agent_access;
mod agents;
mod authentication;
mod blobs;
mod extensions;
mod extraction;
mod media;
mod ports;
mod registry;
mod roles;
mod tool_access;
mod tool_calls;
mod types;
mod usage;
mod workspace_access;
mod workspaces;

pub use self::{
    agent_access::{Agents, AgentsErrorKind},
    agents::{
        AgentCollection, AgentKind, AgentParent, AgentPosition, AgentSection, AgentSummary,
        AgentsFilter, AgentsPage, AgentsQuery, AgentsScope, AgentsUpdates, ChildFilter, ChildState,
        CollectionRevision, InboxAction, InboxFilter, InboxState, agent_pinned, agent_title,
    },
    authentication::{
        AuthenticationKind, AuthenticationMethod, Connection, Credential, Credentials, OAuthClient,
        OAuthConfig, OAuthEndpoints, OAuthRegisteredClient, OAuthRegistration, OAuthServer,
    },
    blobs::{
        BlobMetadata, Blobs, BlobsErrorKind, ImageDimensions, NoBlobs, blob_uri, parse_blob_uri,
    },
    extensions::Extension,
    extraction::{
        AudioClip, AudioInfo, Crop, ExtractedMedia, Extraction, ImageSampling, Media,
        MediaErrorKind, MediaInfo, MediaOutput, TimedImage, VideoInfo,
    },
    media::{audio_video_type, is_audio_video},
    ports::{Queries, QueriesErrorKind},
    registry::{Registry, RegistryErrorKind},
    roles::{RoleStore, RoleStoreErrorKind, RoleVersion, StoredRole},
    tool_access::{AgentTool, CallState, ToolAccess, ToolAccessErrorKind},
    tool_calls::{
        MessageCounts, PendingToolCall, TaskHandleProperty, TaskStatus, TaskWait, ToolCalls,
        ToolCallsErrorKind, ToolCallsState,
    },
    types::{
        AgentActivity, AgentMetadata, AgentUpdates, EventDirection, EventQuery, EventRecord,
        EventsPage, MessageRecord, Preview, PreviewContent, QueryResponse, QueryUpdate, Revision,
        ToolCallRecord, TurnEndEvent, TurnStatus,
    },
    usage::{
        UsageDimension, UsageInterval, UsageKind, UsageLedger, UsageModel, UsageQuery, UsageTotal,
    },
    workspace_access::{
        BoundWorkspace, Checkpoint, InvocationState, WorkspaceAccess, WorkspaceResolution,
        WorkspaceResolvers, WorkspaceSource,
    },
    workspaces::{
        CapturedOutput, RoleWorkspace, Workspace, WorkspaceActor, WorkspaceCommand,
        WorkspaceContext, WorkspaceExit, WorkspaceId, WorkspaceName, WorkspaceOutput,
        WorkspaceTarget, WorkspaceWrite, Workspaces, WorkspacesErrorKind,
    },
};
