# Changelog

## [3.2.0](https://github.com/solana-foundation/kora/compare/v3.1.0...v3.2.0) (2026-12-23)


### Features

* **lib:** add pq_key_registry plugin for sponsored PQ key registration ([#832](https://github.com/solana-foundation/kora/issues/832)) ([a15cbd1](https://github.com/solana-foundation/kora/commit/a15cbd1d167922d0bc10c8bf558f92f8f099ffb0))
* **lib:** add starkraft plugin for sponsored PQ key registration ([#829](https://github.com/solana-foundation/kora/issues/829)) ([838eb46](https://github.com/solana-foundation/kora/commit/838eb460b642f34670b60bcb568d3d031ac4e022))
* **oracle:** add CoinGecko and Custom price sources ([#841](https://github.com/solana-foundation/kora/issues/841)) ([388a0cb](https://github.com/solana-foundation/kora/commit/388a0cb5e0563089a9763cc34727a8a2b42aa77c))


### Bug Fixes

* **deps:** resolve dependency audit advisories ([#828](https://github.com/solana-foundation/kora/issues/828)) ([c2bb526](https://github.com/solana-foundation/kora/commit/c2bb526cdc85d7860a0030ca02810a5346964ca4))
* **lib:** reconstruct createAccountAllowPrefund CPIs ([#831](https://github.com/solana-foundation/kora/issues/831)) ([90ddca6](https://github.com/solana-foundation/kora/commit/90ddca67b5f5da00b7eb80ef27a405126f81e21d))
* **rpc:** close the breaker when a 4xx answers the half-open probe ([#856](https://github.com/solana-foundation/kora/issues/856)) ([b6d9d28](https://github.com/solana-foundation/kora/commit/b6d9d28eb465dfc290e08145741ad0097b5081e9))


### Performance Improvements

* **lib:** reuse simulated fee when message is unchanged ([#855](https://github.com/solana-foundation/kora/issues/855)) ([0d75b32](https://github.com/solana-foundation/kora/commit/0d75b32ecb711e51b4420d471e40b94437e03b2c))
* **token:** batch SPL payment account reads ([#840](https://github.com/solana-foundation/kora/issues/840)) ([c798de9](https://github.com/solana-foundation/kora/commit/c798de9872544a1e8ff15d434a80869f0b89ae9a))

## 3.1.0 - 2026-12-09

Includes commits after the audited-through commit; see `audits/AUDIT_STATUS.md`.


### Behavior Changes

- with `spl_token.allow_set_authority = true` and no `payment_address`, payments in legacy SPL Token no longer count, since the fee payer's associated token account can be re-authorized. Token-2022 payments outside the native mint still count (#819)

- a `max_request_body_size` above `u32::MAX` fails `config validate` and `rpc start`, and an oversized request body is rejected with 413 before authentication (#819)


### Bug Fixes

- harden fee payer flows, payment destinations and request body size (#819)

- require the fee payer to stay a plain System account across bundles (#818)

- load partial spl_token and nonce policy sections (#810)


### Documentation

- clarify that releases may include unaudited commits

- correct bundle method defaults in the operator config reference (#803)

- show the RPC start command in the README (#791)


### Features

- add multi-endpoint RPC failover (#817)

- add sponsor_only_programs config parameter (#816)


### Refactoring

- share `fee_payer_signs` and SPL token movement iteration (#797)

## ts-sdk-v0.3.0 - 2026-11-24

First stable 0.3 release, for Kora nodes 3.x. This section covers what is new since ts-sdk-v0.3.0-beta.3. Earlier 0.3.0 betas are described in their GitHub releases (ts-sdk-v0.3.0-beta.0, beta.2 and beta.3).


### Breaking Changes

- build v1 transactions (SIMD-0385) in the kit planner and executor, with the compute budget in the message config; `computeUnitPrice` is replaced by `priorityFeeLamports` (#688)

- peer dependency moves to `@solana/kit` ^8.4 (#734)

- `executeTransactionMessage` returns `{ signature }` instead of a bare signature (#635)

- `SplTokenInstructionPolicy` adds required `allow_unwrap_lamports` and `allow_withdraw_excess_lamports` (#782)

- `Token2022InstructionPolicy` adds required `allow_initialize_extension_authority`, `allow_initialize_interface_extension`, `allow_reallocate`, `allow_unwrap_lamports`, `allow_update_extension_authority`, `allow_withdraw_excess_lamports` and `allow_withdraw_withheld_tokens` (#739, #782)


### Features

- allow an explicit loaded accounts data size limit; setting both v1 resource limits skips simulation (#688)

- accept `@solana/kit-plugin-rpc` 0.22 and `@solana-program/token` 0.18 as peers


### Bug Fixes

- pin the discovered payer in kit fee estimation and submission (#747)

- send unsigned wire for fee estimation in kit executor (#633)


## 3.0.0 - 2026-11-24

First stable release since 2.0.5. It includes every 2.1 and 2.2 beta. Audit status for this tag is in `audits/AUDIT_STATUS.md`.


### Breaking Changes

#### Removed

- `type = "crossmint"` in signers.toml is no longer accepted (#715)

- the `transferTransaction` JSON-RPC method, the `docs` cargo feature and `kora openapi` are removed (#770)

- getConfig no longer returns `validation.cross_cluster_endpoints` (#782)

#### Config and deployment

- usage limit `instruction` rules on instructions that can never be counted now fail `config validate` and `rpc start` (#782)

- a `rediss://` cache URL is a startup error. With the cache enabled, startup calls `getGenesisHash` and cache keys are namespaced by cluster, so the cache starts cold (#782)

- docker-compose requires `REDIS_PASSWORD`, no longer publishes Redis on the host, and the shipped redis.conf sets `protected-mode yes` (#782)

- fee payer token transfers, burns, approvals and token account handoffs need the mint in `allowed_tokens` (#782)

- Token-2022 flags (#782):
  - withheld fee withdrawals need `allow_withdraw_withheld_tokens`
  - TokenMetadata Initialize, TokenGroup InitializeGroup and InitializeMember need `allow_initialize_interface_extension`
  - PermissionedBurn Initialize needs `allow_initialize_extension_authority`

- `blocked_mint_extensions` is enforced on fee payer transfers, burns and approvals, and on Pause and Resume (#782)

- `allow_assign` no longer allows reassigning the fee payer to a non-System owner (#782)

- the fee payer can never be created, initialized as a nonce account or retyped, whatever the policy flags (#782)

- `alt.allow_close` and loader-v3 Close of the fee payer must refund the fee payer, and `allow_upgrade` with the fee payer as authority must spill to the fee payer (#782)

- Stake and Vote instructions or CPIs that reference the fee payer are rejected (#782)

#### Fees and outflow

- fee payer burns, approvals, unwraps, excess withdrawals, owner or close authority handoffs, nonce authority handoffs and multisig movements count against `max_allowed_lamports` and margin pricing. Mints without a price fail (#782)

- a bundle's fee payer outflow is capped against `max_allowed_lamports` as a whole, not per member (#782)

- quotes can be higher:
  - the Lighthouse assertion's priority fee is charged
  - the default compute unit limit counts compute budget instructions
  - a scheduled Token-2022 transfer fee increase is charged at the higher fee
  - ScaledUiAmount and InterestBearing mints are valued conservatively

  (#782, #783)

#### Clients

- signAndSendTransaction and signAndSendBundle reject required co-signer signatures that do not verify, even with `sig_verify = false` (#782)

- signBundle adds a Lighthouse assertion to every member it signs, so clients must re-sign every member (#782)

- payment validation rejects unchecked transfers with mismatched mints and PermissionedBurn from a payment account. gas_swap needs the token transfer to be the only token instruction (#782)

- a payment counts only into a token account with no close authority, or a separate `payment_address` as close authority. When the payment address is the fee payer and `allow_close_account` or `allow_set_authority` is on for that token program, only the fee payer's associated token account counts (#786)

- the fee payer never closes a token account it owns, or one missing before the transaction, even with `allow_close_account` (#786)

#### deploy_authority plugin and kora-deploy

- upgrade kora-deploy. Loader-v3 buffer writes, deploys, upgrades and buffer closes through the plugin need the buffer keypair's signature, and deploys also need the program keypair's (#782)

- with the deploy registry allowlisted, ExtendProgramChecked needs the registered owner's signature (#782)


### Bug Fixes

- Lighthouse bundle order, skipped assertion fee, example buffer close and url advisory (#783)

- harden fee payer guards, payments, Token-2022 policy, signing and error sanitization (#782)

- enforce strict fixed pricing when signing bundles (#774)

- warn on every enabled fee payer policy flag (#773)

- unify payment detection across fee, validation and usage (#772)

- pin the discovered payer in kit fee estimation and submission (#747)

- count WithdrawNonce from the fee payer itself as fee payer outflow (#743)

- make Token-2022 lamport flags take effect and extend drain props (#725)

- validate payments against requirements in facilitator (#727)

- gate fee payer as new or freeze authority in token policy (#729)

- keep signer balance gauge on RPC fetch failure (#723)

- bound HMAC timestamp skew and reject overflowing timestamps (#722)

- size buffer writes to the loader's instruction data limit (#690)

- propagate local unit test failures (#672)

- reject zero fee payer balance metrics interval (#673)

- reject v1 transactions that cannot execute (#654)

- allow Token-2022 metadata and group instructions (#590)

- send unsigned wire for fee estimation in kit executor (#633)


### Documentation

- link hosted Kora node providers from the README (#767)

- add disclaimer to readme (#761)

- trim CLAUDE.md and skills to gotchas, adopt CONTRIBUTING (#655)


### Features

- add create_account_only_via fee payer policy (#732)

- add global pre-auth explicitly rejecting rate limiter (#719)

- gate Token-2022 Reallocate behind fee_payer_policy.token_2022.allow_reallocate (#739)

- build v1 transactions in the kit planner and executor (#688)

- add allowed_transaction_versions validation option (#724)

- report whether signTransaction appended a Lighthouse assertion (#675)

- add RejectionReason enum and http_rejections_total counter (#669)

- send deployer and reaper transactions as tx v1 (#686)

- support multiple `API` keys (#663)

- make CORS allow origins configurable (#658)

- add max_priority_fee_lamports validation config (#638)

- add support for v1 transactions (#627)

- opt-in support for confidential Token-2022 instructions (#628)


### Performance

- compute fee payer outflow once per transaction (#771)


### Refactoring

- remove dead code and deprecated surface (#770)

- pass transactions to plugins by shared reference (#728)

- remove duplicate code, extract common utils, separate code by concern and general cleanup (#708)

- remove dead test helpers and redundant tests (#685)

- return execution context from Kora transaction plan executor (#635)


### Testing

- add outflow cap props, validator and LiteSVM fuzz targets, seed corpus (#731)

- size the smoke suite's inflated deploy from cluster rent (#693)

- run every integration phase on an embedded surfpool harness (#667)

- add Loader v4 fee-payer drain property coverage (#650)

- add BPF Loader Upgradeable fee-payer drain property coverage (#651)

- add SPL Token fee-payer drain property coverage (#649)

- cover ALT fee-payer policy (#648)

- split fee-payer drain props into one file per program type (#640)

- stop Redis tests from flushing the shared DB (#630)

- add System nonce roles to fee-payer drain property test (#625)

- add fuzzing harness and fee-payer property tests (#618)


## 2.2.0-beta.8 - 2026-07-29


### Bug Fixes

- security hardening for transaction validation and fee-payer accounting (#620)

- bundle-aware fee estimation for cross-leg ATA creation (#606)

- make multi-rule limit enforcement all-or-nothing (#571)

- align fee estimation and config validation with runtime behavior (#603)

- startup and config hardening (auth flags, usage-limit rules, signer pool, transfer-hook warning) (#602)

- support mint-level setAuthority in CPI inner instruction reconstruction (#589)

- move @solana/kit integration to a /kit subpath so the main entry bundles (#581)

- pin Docker builder to bookworm to match runtime glibc (#575)

- exit with status 1 on config validation failure (#567)

- atomic usage limit enforcement across concurrent requests (#463)

- cache payment-side token prices and add oracle HTTP timeouts (#529)

- redact http url path and query in error messages (#552)

- count programdata in the loader CreateAccount pairing check (#543)

- harden deploy_authority against further fee-payer drains (#542)

- guard fee-payer-funded CreateAccount to loader-owned accounts (#541)

- skip empty key vars (#469)

- support SyncNative in CPI inner instruction reconstruction (#468)

- enforce fee-payer policy for multisig co-signers (#456)

- allow empty allowed_tokens under Free pricing + unblock devnet-deploy-paymaster example (#452)

- validate extension security metadata (#447)

- classify transfercheckedwithfee as transfer (#446)

- harden Token-2022 extension catch-all and parse failures (#434)

- account for alt close outflow (#445)

- separate probe reservation from selection (#442)

- enforce strict fixed pricing when token quote floors to zero (#444)

- derive Token-2022 payment ATAs with correct program id (#443)

- increase probe lease to 60s to cover worst-case signing (#441)

- simulate bundle sequentially before signing when sig_verify=false (#439)

- warn on unvalidated programs in allowed_programs (#433)

- verify payment owner is a signer before quota attribution (#440)

- track nonce withdrawal outflow when fee payer is authority (#435)

- reject token decimals > 19 to prevent overflow in fee calculation (#432)

- validate CreateAccount owner program against allowed list (#431)

- harden fee payer protection against ATA rent drain and net-zero payment exploits (#428)

- validate signed txs with sequential simulation (#425)

- enforce transfer-hook checks in free pricing (#423)

- correct token2022 permanent delegate warning scope (#420)

- enforce fee payer policy for ALT instructions (#419)

- bypass cache for payment-critical account reads (#418)


### Features

- reject unknown keys in kora.toml via deny_unknown_fields (#609)

- batch-fetch and cache address lookup tables for V0 transactions (#565)

- support p-token batch and lamport instructions (#591)

- support CreateAccountAllowPrefund instruction (#578)

- expose HTTP timeout configuration for remote signer providers (#530)

- replace vec pubkey with hashset (#551)

- extend CreateAccount pairing guard to loader-v4 (#549)

- structured numeric RPC error codes (#424)

- cross-cluster mint validation (#464)

- add BPF Loader Upgradeable (loader-v3) policy + plugin coverage (#453)

- add DeployAuthority plugin for devnet-deploy paymasters (#451)

- add loader-v4 fee-payer policy for program deployment (#449)

- add must_call_programs validation rule (#422)

- block compute-only transactions (#421)

- sync solana-keychain to 1.0.1 and add new signer adapters (#416)

- implement graceful retry and timeout for remote signers (#412)

- add health monitoring and automatic failover for signer pool (#399)

- add docker compose for 1-click facilitator deploy (#414)


### Testing

- fix flaky unit tests (config-mock and metrics-registry races) (#600)

- speed up integration runner, measure integration coverage, extend CI matrix (#557)

- add loader-v3 deploy lifecycle integration test + open up plugin-guarded ops (#459)

## 2.2.0-beta.7 - 2026-03-27


### Bug Fixes

- accept TransactionSigner in getPaymentInstruction source_wallet (#402)


### Documentation

- align guidance with hotfix publish flow (#407)

## 2.2.0-beta.6 - 2026-03-20


### Bug Fixes

- harden docker publish workflow run guard (#396)

- harden CPI inner-instruction reconstruction edge cases (#394)

- stabilize bundle, lighthouse header, and transfer-hook tests (#392)

- improve cherry-pick-sync to handle squash-merged sync PRs (#387)


### Features

- add swap_gas plugin + plugin infrastructure (#383)

- add cherry-pick-sync skill (#385)

## 2.0.5 - 2026-03-11


### Bug Fixes

- add repository url for npm trusted publisher provenance (#376)

## ts-sdk-v0.2.0 - 2026-03-09


### Bug Fixes

- add ESLint v9 flat config with @solana/eslint-config-solana (#371)

- update Rust version to 1.88 for time crate compatibility (#364)

- add missing signature field to SignAndSendTransactionResponse (#353)

- grant pull-request write for fork live marker comment (#360)

- guard against null head.repo when fork is deleted (#358)

- handle missing mint in transfer fee calculation and fix program_id checks (#349)

- patch remaining dependabot security vulnerabilities (#348)

- patch 6 dependabot security vulnerabilities (#346)


### Documentation

- add CONTRIBUTING.md and SECURITY.md (#340)


### Features

- implement paymaster client with kit plugin interfaces (#354)

- add kora-client and kora-operator skills (#342)

## 2.0.4 - 2026-02-03


### Bug Fixes

- clear JUPITER_API_KEY env var in jupiter oracle test (#329)

- sign if create ata ix found (cherry-pick from #267) (#327)


### Features

- add Claude skill for automated full release workflow (#330)


### Refactoring

- migrate from jupiter lite API to v3 pro API (#321)

## ts-sdk-v0.1.2 - 2026-01-28


### Documentation

- update sdk readme for release (#314)

- update examples to @solana/kit v5.x and add typechecks (#309)

- update readme with latest release and absolute logo path (#307)


### Features

- add kit plugin with typed responses (#311)

## 2.0.3 - 2026-01-21


### Hotfix

- (PRO-747) Improved Durable Nonce handling & security (#303)

## 2.0.2 - 2026-01-12


### Bug Fixes

- harden sig_verify, oracle staleness, transfer fees, and CPI stubs (#378)

- validate rpc cache redis connection at startup (#375)

- verify required env vars exist during config validation (#374)

- preserve RPC errors in transfer_transaction source ATA lookup (#373)

- add context message to ConfigError variant (#368)

- validate pubkey format in config arrays (#352)

- grant pull-request write for fork live marker comment (#359)


### Cherry-pick

- Hotfix example packages and Jupiter v3 API migration (#326)


### Documentation

- add comprehensive rustdoc for public RPC types (#356)


### Features

- add createKitKoraClient for plugin-based gasless transactions (#388)

- cache blockhash in redis (5s TTL) (#361)

- add Claude skill for automated full release workflow (#328)


### Refactoring

- reduce error boilerplate with a from-impl macro (#362)


### Testing

- migrate TS integration tests to LiteSVM (#389)

- complete FeePayerPolicy unit test matrix (#365)

- add missing retry and price bounds test coverage (#370)

- add comprehensive unit tests for instruction parsing (System, SPL, Token-2022) (#355)


### Hotfix

- (PRO-639) Fix big transaction causing error when using v0 transaction (#297)

## ts-sdk-v0.2.0-beta.4 - 2026-01-29


### Documentation

- update sdk readme for release (#314)


### Features

- add reCAPTCHA support to TypeScript client (#317)

## 2.2.0-beta.5 - 2026-02-03


### Cherry-pick

- Hotfix example packages and Jupiter v3 API migration (#326)


### Features

- add Claude skill for automated full release workflow (#328)

## ts-sdk-v0.2.0-beta.4 - 2026-01-29


### Documentation

- update sdk readme for release (#314)


### Features

- add reCAPTCHA support to TypeScript client (#317)

## 2.2.0-beta.4 - 2026-01-29


### Features

- add Lighthouse protections for fee payer protection for sign endpoints (#315)

## ts-sdk-v0.2.0-beta.3 - 2026-01-27


### Documentation

- update examples to @solana/kit v5.x and add typechecks (#309)


### Features

- add reCAPTCHA support for protected endpoints (#301)

- add kit plugin with typed responses (#311)

- update solana-keychain to v0.2.1 and add KMS and Fireblocks sig… (#308)

## 2.2.0-beta.3 - 2026-01-21


### Features

- add transactions_to_sign parameter to bundle endpoints (#302)
- implement granular usage tracking with rule-based limits (#300)

## 2.2.0-beta.2 - 2026-01-12


### Documentation

- add jito bundle example code (#295)


### Features

- (PRO-638) Estimate fee for Jito bundle endpoint (#296)


### Hotfix

- (PRO-639) Fix big transaction causing error when using v0 transaction (#297)

## 2.2.0-beta.1 - 2026-01-09


### Bug Fixes


### Documentation


### Features

- (PRO-605) Jito bundle support (#291)

### Refactoring


### Bugfix


## 2.1.0-beta.0 - 2026-01-05


### Features

- add prerelease detection for Rust and TypeScript SDK workflows

## ts-sdk-v0.1.1 - 2026-01-05


### Bug Fixes

- resolve race condition in usage tracker (#273)

- add missing signature field to SignAndSendTransactionResponse (#270)

- update readme url to docs (#269)

- sign if create ata ix found (#267)


### Documentation

- update x402 guide to x402 v2 spec (#272)

- add deploy sample & cleanup (#265)


### Refactoring

- limit access to config's singleton (#263)

## 2.0.1 - 2025-11-24


### Bug Fixes

- Readme in cargo.toml for crates.io

## v2.0.0 - 2025-11-24

### Documentation

- redirect docs content to launch.solana.com (#255)

- (PRO-278) add documentation for usage limits (#218)

- (PRO-146) add full client flow example & guide (#199)

- add CLI docs and update existing docs (#195)

- (PRO-237) release punchlist (#193)

- (PRO-220) update config docs (redis & spl22) (#181)

- (PRO-75) add TypeDoc auto-documentation (and PRO-148) (#149)

- add CONFIGURATION.md (#136)

- readme refresh (#134)

- add operator signers doc (PRO-39) (#127)

- add kora overview & operator docs (#112)

- Add Quick Start Guide for Local Development Setup (#96)


### Features

- (PRO-262) Implement usage limit feature with Redis support (#215)

- (PRO-263) Add transfer hook example and related infrastructure (#213)

- (PRO-268)  Enhance fee estimation with transfer fee calculation… (#212)

- (PRO-261) add signature verification flag to transaction methods (#208)

- allow any spl paid token flag (#175)

- Integration testing rehaul (#198)

- (PRO-246) Enhance TypeScript SDK with auto instruction parsing from b64 messages (#196)

- unit testing coverage (#190)

- (PRO-144) Add getPaymentInstruction SDK method (#192)

- (PRO-231): add get_signer_payer method (#188)

- (PRO-215) implement multi-signer support with different strategies (#184)

- (PRO-160) add fee payer balance tracking via metrics (#183)

- (PRO-162) Implement Redis caching for account data (#180)

- (PRO-212) token 2022 improvements (#179)

- Implement payment instruction fee estimation and validation (#178)

- add initialize-atas command for payment token ATAs & custo… (#173)

- add metrics collection and monitoring for Kora RPC (PRO-61) (#161)

- (PRO-149) (PRO-153) Improve process transfer transaction, so that if the ATA doesn't exists, we can process with the Mint for TransferChecked (#157)

- (PRO-70) implement compute budget handling for transaction fees (calculate priority fee instead of estimating) (#129)

- (PRO-140) enhance configuration validation with RPC options (#142)

- (PRO-141) enhance fee payer policy with burn and close account … (#140)

- add configuration validation enhancements and CLI options (#130)

- (PRO-69) Implement API Key and HMAC Authentication for Kora RPC (#119)

- (PRO-50) enhance token price calculations and fee estimation (#126)

- (PRO-70) implement compute budget handling for transaction fees (calculate priority fee instead of estimating) (#123)

- add pricing model configuration for transaction validation (PRO-56) (#114)

- enhance Kora configuration and RPC method handling (PRO-53) (#116)

- Update dependencies and refactor transaction handling to support Vers… (#108)

- Added other methods to total outflow calculation (#100)

- improved fee payer protection (#99)

- Implement TokenInterface trait and migrate tokenkeg usage (#41)

- Implement TokenInterface trait and migrate tokenkeg usage

- add openapi (#22)


### Refactoring

- Enhance margin and token value calculations with overflow p… (#252)

- (PRO-213) Inner instruction support + refactor to have support of lookup tables and inner instructions across all of Kora (#177)

- Main PR representing refactoring & code clean up & organiza… (#146)

- remove net-ts SDK and related scripts (#145)

- CI workflows and add reusable GitHub Actions
