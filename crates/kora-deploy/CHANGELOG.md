# Changelog

## [0.3.0](https://github.com/solana-foundation/kora/compare/kora-deploy-v0.2.0...kora-deploy-v0.3.0) (2026-12-23)


### ⚠ BREAKING CHANGES

* clients writing loader-v3 buffers through a node with the deploy_authority plugin must mark the buffer as a signer and sign with it.

### Features

* **deploy:** send deployer and reaper transactions as tx v1 ([#686](https://github.com/solana-foundation/kora/issues/686)) ([29023f8](https://github.com/solana-foundation/kora/commit/29023f8e077e0cd12ba9b97c31f053be2d0182ee))
* **kora-deploy:** add resume capability and buffer cleanup on transient failures ([#614](https://github.com/solana-foundation/kora/issues/614)) ([9f03b56](https://github.com/solana-foundation/kora/commit/9f03b56e83fe60964d8444930f963bd1cc1d6644))
* **kora-deploy:** support resumable program upgrades and shared write engine ([#775](https://github.com/solana-foundation/kora/issues/775)) ([6176946](https://github.com/solana-foundation/kora/commit/6176946dad4182dcb52dda1ab6d8239b67d60d91))


### Bug Fixes

* **deploy:** size buffer writes to the loader's instruction data limit ([#690](https://github.com/solana-foundation/kora/issues/690)) ([2d024ff](https://github.com/solana-foundation/kora/commit/2d024ff805212511d0f13368b5fe9ef5a46abddc))
* harden fee payer guards, payments, Token-2022 policy, signing and error sanitization ([#782](https://github.com/solana-foundation/kora/issues/782)) ([5eacfb9](https://github.com/solana-foundation/kora/commit/5eacfb953aeff737a583849fdab349ffbccce2f4))
* **kora-deploy:** harden `sanitize_message` and replace `cleanup_buffer!` ([#811](https://github.com/solana-foundation/kora/issues/811)) ([597371a](https://github.com/solana-foundation/kora/commit/597371a150fcf71801b564f99f423a8179af6584))
