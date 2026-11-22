//! Snipe-IT REST API client and 6-level location resolver for Label-Agent.

pub mod client;
pub mod error;
pub mod mcp_client;
pub mod models;

pub use crate::client::{
    InventoryConfig, InventoryRepository, SnipeItClient, DEFAULT_INVENTORY_URL,
};
pub use crate::error::InventoryError;
pub use crate::mcp_client::{
    sanitize_mcp_schema_for_gemini, DestructiveToolPolicy, HttpMcpClient, McpBridge,
    McpToolDeclaration, DEFAULT_MCP_URL,
};
pub use crate::models::{AssetDto, LocationDto, PaginatedResponse};
