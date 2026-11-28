---
name: tls-stack
description: 客户端必须用 rustls、ring 和内置 Mozilla 根证书；升级 HTTP 或 WebSocket 依赖前读
metadata:
  type: project
  scope: reqwest、tokio-tungstenite、vendored napcat-link 与发布二进制
  status: active
  last_verified: 2026-11-29
---

- 现有 HTTP 客户端用关闭默认特性的 reqwest 0.12 + `rustls-tls`，它选 `ring` 和 `webpki-roots`。
  主 crate 与 vendored napcat-link 的 WebSocket 都用 `rustls-tls-webpki-roots`；同一份 rustls
  由 reqwest 启用 `ring`。不要引入 `native-tls`、`openssl-sys` 或 `aws-lc-rs`。
- 在已核对的 reqwest 0.13.5 中，`default-tls` 选 `rustls`，其 provider 是 `aws-lc-rs`；
  `rustls-no-provider` 不选任何 provider，但两种 rustls 特性都默认用 `rustls-platform-verifier`。
  原有的 `rustls-tls-webpki-roots` 等根配置特性已移除。仅改特性不能保留原行为，因此仍锁定 0.12。

**Evidence:** `Cargo.toml` 的 reqwest 与 tokio-tungstenite 条目、`vendor/napcat-link/Cargo.toml`
的同名条目、`Cargo.lock` 的 `ring` 0.17.14 与 `webpki-roots`。第二轮升级在 Windows 上反查
三种禁用包均不存在，按 CI 参数运行的 `cargo deny check` 四项通过。发布包 reqwest 0.13.5
的 `Cargo.toml` `[features]`、`src/tls.rs` 和 `src/async_impl/client.rs` 可复核新版行为。

**Recheck when:** reqwest 新版本增删 TLS 特性，换 TLS 依赖、验证方式或发布目标，或有人提议改变信任根来源。

**Why:** 发布二进制要在各发行版使用同一套根证书，不依赖系统证书库或动态 OpenSSL。换成 AWS-LC
会引入额外的 C/汇编构建与许可证审核，不能作为升级 HTTP 依赖的附带变更。

**How to apply:** 若另行批准用代码配置 reqwest 0.13.5，关默认特性，选 `rustls-no-provider`，
并显式启用 rustls 的 `ring`。用该 provider 和填入 `webpki_roots::TLS_SERVER_ROOTS` 的
`rustls::RootCertStore` 构造 `rustls::ClientConfig`，对每个 HTTP 客户端通过
`tls_backend_preconfigured` 传入。这样不使用平台 verifier。reqwest 与显式依赖的 rustls
版本须统一；不能只替换 feature 名或关闭证书校验。对升级后的锁图重跑禁用包反查与 `cargo deny`。
