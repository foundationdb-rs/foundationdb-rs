# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0](https://github.com/foundationdb-rs/foundationdb-rs/compare/foundationdb-simulation-tracing-v0.1.0...foundationdb-simulation-tracing-v0.2.0) - 2026-12-22

### <!-- 0 -->⚠️ BREAKING CHANGES

- Feat!: build once against the newest header and drop the fdb-X_Y features



## [0.1.0](https://github.com/foundationdb-rs/foundationdb-rs/releases/tag/foundationdb-simulation-tracing-v0.1.0) - 2026-12-08

### <!-- 0 -->⚠️ BREAKING CHANGES

- Borrow metric sinks for their callback lifetime

### <!-- 1 -->🚀 Features

- Feat(simulation-tracing): add tracing subscriber bridging to the simulator trace log
- Feat(simulation-tracing): forward span context via tracing-subscriber registry

### <!-- 2 -->🐛 Bug Fixes

- Filter tracing bridge by level


