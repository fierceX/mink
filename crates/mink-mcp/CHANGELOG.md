# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.1](https://github.com/fierceX/mink/compare/mink-mcp-v0.1.0...mink-mcp-v0.1.1) - 2026-12-06

### Fixed

- *(mink-mcp)* resolve search_tools deadlock, tighten rim/HTTP/media security, and bound dirty refreshes
- *(mcp)* 白名单只收 hub 真正注册的工具名
- *(server)* MCP 元工具按 hub 就绪动态增删，配置报错不再回显内容

### Other

- *(release)* prepare v0.12.0 release versions, packaging checks, and CHANGELOG
- 修正 mink-mcp 与 mink-server 的 rustfmt 偏差
