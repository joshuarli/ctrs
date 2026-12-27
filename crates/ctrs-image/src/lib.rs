//! Images on the host: references, registry pulls and the blob store.

#![forbid(unsafe_code)]

pub mod archive;
pub mod b64;
pub mod cancel;
pub mod http_client;
pub mod reference;
mod transport;
pub mod insecure;
pub mod registry;
pub mod store;
pub mod tags;

pub use cancel::Cancel;
pub use reference::Reference;
pub use registry::{Client, Credentials, Platform, Progress, PushProgress, goes_through_proxy, set_certificate_source, set_proxy_source};
pub use store::{BlobWriter, Image, Layer, Lease, RunConfig, Store};
