//! Byte source for a transfer.
//!
//! Per-file presigned GET with HTTP Range / parallelism, or a single zip stream.
//! Storage-agnostic: S3/CloudFront presigned URLs or the server zip endpoint.
