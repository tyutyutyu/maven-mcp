//! The MCP server layer: the argument types, the tool definitions and their handlers. Each
//! topic lives in its own module below `server/`; this file only declares them and the server
//! state they share.

use std::sync::{Arc, Mutex};

use rmcp::handler::server::router::tool::ToolRouter;
use tokio::sync::Semaphore;

use crate::blocking::HeavyWork;
use crate::config::Config;
use crate::index_cache::PersistentIndexCache;
use crate::project_cache::ProjectCache;
use crate::runtime_stats::RuntimeStatusPublisher;

mod classpath_failure;
mod classpath_resolution;
mod failure;
mod handler;
mod index_build;
mod index_persist;
mod persistence;
mod progress;
mod project_index;
mod requests;
mod response_limit;
mod result_paging;
mod result_store;
mod runtime_publish;
mod tool_call;
mod tools_index;
mod tools_maven;

pub use requests::{
    ArtifactApiDiffRequest, ArtifactHealthRequest, ClassDescriptionRequest, ClassListRequest,
    ClassMemberSearchRequest, ClassReferenceRequest, ClassVisibility, CoverageGapRequest,
    DeclarationSourceRequest, DependencyResolutionRequest, DependencyTreeRequest,
    EntrySearchRequest, FocusedTestRequest, JarContentSearchRequest, JarEntryRequest,
    MavenArgumentsRequest, MavenClasspathRequest, MavenLifecycleRequest, PomDescriptorRequest,
    ProjectModuleRequest, ProjectPathRequest, ProviderSearchRequest, RefreshResult, RefreshStatus,
    ResultPageRequest, Results, SearchRequest, SourceRequest, SourceSearchRequest,
    TestClassListRequest, TypeHierarchyRequest, VersionsRequest,
};

use persistence::Persistence;
use result_store::ResultStore;

#[derive(Debug, Clone)]
pub struct MavenMcpServer {
    config: Config,
    execution_permit: Arc<Semaphore>,
    heavy_work: HeavyWork,
    /// Cache validation and in-memory class name search, apart from the heavy jobs.
    light_work: HeavyWork,
    /// The cache writes that follow published builds, apart from the heavy jobs, so that they
    /// never take a slot that a request waits for.
    persist_work: HeavyWork,
    persistence: Persistence,
    projects: Arc<Mutex<ProjectCache>>,
    /// The on-disk index cache shared with other processes, unless disabled.
    index_cache: Option<Arc<PersistentIndexCache>>,
    /// `None` when registration failed at startup; statistics are diagnostic only.
    runtime_status: Option<Arc<RuntimeStatusPublisher>>,
    /// Oversized tool results awaiting `read_tool_result_page`; process memory only.
    results: Arc<Mutex<ResultStore>>,
    tool_router: ToolRouter<Self>,
}
