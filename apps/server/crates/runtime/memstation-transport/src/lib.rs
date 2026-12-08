//! memstation-transport: HTTP (Axum), GraphQL (async-graphql), and gRPC (Tonic).

pub mod pb {
    tonic::include_proto!("memstation.v1");
}

pub mod graphql;
pub mod grpc;
pub mod http;
pub mod state;

pub use graphql::{GraphqlRequestContext, MemStationSchema, build_schema};
pub use grpc::{
    AdminGrpc, GatewayGrpc, HealthGrpc, MemoryDataGrpc, MemoryGrpc, WorkspaceAdminGrpc,
    build_grpc_router,
};
pub use http::build_router;
pub use state::{AppState, DataReadyCheck, TaskPublisher};
