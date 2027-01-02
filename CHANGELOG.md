# Changelog

## [0.2.24](https://github.com/loonghao/msvc-kit/compare/v0.2.23...v0.2.24) (2027-01-02)


### Bug Fixes

* **ci:** update release test and allow two-segment MSVC lock versions ([24b1122](https://github.com/loonghao/msvc-kit/commit/24b1122c137067e3c96be9b8049b2e38c84293d9))
* **lock:** reject legacy VS2015 14.0 while allowing modern two-segment MSVC versions ([7e2d8ff](https://github.com/loonghao/msvc-kit/commit/7e2d8ffe9d7d1df5011b6448c11572802087d76b))


### Dependencies

* update Rust crate zip to v9.4.1 ([901f20f](https://github.com/loonghao/msvc-kit/commit/901f20f4f4d6d4f9825b145b23c33736e7b8da01))


### Miscellaneous

* merge main into test/downloader-refetch-assert-request-count ([46a0d99](https://github.com/loonghao/msvc-kit/commit/46a0d9941124fd064c7393face22f5b14848d1fd))

## [0.2.23](https://github.com/loonghao/msvc-kit/compare/v0.2.22...v0.2.23) (2026-10-25)


### Bug Fixes

* **downloader:** name the failing payload and retry corrupted transfers ([2446f3f](https://github.com/loonghao/msvc-kit/commit/2446f3f2fddd4ebe9929f1bae5d50678523e8a27))
* make VS 2026 (v18) downloadable end to end (channel + SDK 10.0.28000 extraction) ([0da6510](https://github.com/loonghao/msvc-kit/commit/0da6510f5606c32176370adc5099f35a81d6af4e))


### Dependencies

* update actions/setup-python action to v7 ([1eb5c9f](https://github.com/loonghao/msvc-kit/commit/1eb5c9f6143cca3ce03efe8fac996e7d296b560c))
* update Rust crate rstest to 0.28 ([8c5ae00](https://github.com/loonghao/msvc-kit/commit/8c5ae002be863e6efdb4df07db92ab0c6a2cf995))
* update Rust crate sha2 to 0.11.1 ([e0c3ab3](https://github.com/loonghao/msvc-kit/commit/e0c3ab35a3444ef04634988a56c9c8d8cea623e9))
* update Rust crate tokio to 1.53.3 ([1a06198](https://github.com/loonghao/msvc-kit/commit/1a06198d1101a79c734c6a0b397aaadaa2c23065))

## [0.2.22](https://github.com/loonghao/msvc-kit/compare/v0.2.21...v0.2.22) (2026-10-13)


### Bug Fixes

* **toolchain:** resolve original VS2015 and early SDK layouts ([f3f92b2](https://github.com/loonghao/msvc-kit/commit/f3f92b2731a6e91f406f15898c4096b541b96aff))

## [0.2.21](https://github.com/loonghao/msvc-kit/compare/v0.2.20...v0.2.21) (2026-10-11)


### Bug Fixes

* **winget:** look up the release PR deterministically and fail loudly ([a6d5a3e](https://github.com/loonghao/msvc-kit/commit/a6d5a3e490e36119aa1cc7303d5c0258156bd0a5))

## [0.2.20](https://github.com/loonghao/msvc-kit/compare/v0.2.19...v0.2.20) (2026-10-11)


### Bug Fixes

* **winget:** fail when GH_TOKEN is missing, and test the installer collapse for real ([6cf7fce](https://github.com/loonghao/msvc-kit/commit/6cf7fce1789b6ecb9f9da1f661aae5698eccf2e7))
* **winget:** rewrite unresolvable blob/HEAD LicenseUrl in generated manifest ([#191](https://github.com/loonghao/msvc-kit/issues/191)) ([c78b878](https://github.com/loonghao/msvc-kit/commit/c78b878bd78f0dc133ce94a9c3f20d8decbd6630))


### Dependencies

* update Rust crate serde_json to v1.0.152 ([f378572](https://github.com/loonghao/msvc-kit/commit/f3785726aeff111b004201aa0b7e659c16fa75aa))
* update Rust crate zip to v9.0.1 ([a3962fd](https://github.com/loonghao/msvc-kit/commit/a3962fdf9ddacd24ecaf39c0a3964c82eecb86b8))

## [0.2.19](https://github.com/loonghao/msvc-kit/compare/v0.2.18...v0.2.19) (2026-10-10)


### Bug Fixes

* **version:** reject ambiguous Windows SDK version selectors ([75f43f3](https://github.com/loonghao/msvc-kit/commit/75f43f35a038accda5e79ec79e39c2f076998523))


### Dependencies

* update loonghao/vx action to v0.9.35 ([d0a4af9](https://github.com/loonghao/msvc-kit/commit/d0a4af9c4ffde37c492d4ef7f4c92c03622ae299))
* update loonghao/vx action to v0.9.36 ([05cb778](https://github.com/loonghao/msvc-kit/commit/05cb77850192dbf2725de686b06317080e1abc8e))
* update loonghao/vx action to v0.9.37 ([a974929](https://github.com/loonghao/msvc-kit/commit/a974929d07b05763a09df9493516a10bf4474819))
* update Rust crate base64 to 0.23 ([19a8b81](https://github.com/loonghao/msvc-kit/commit/19a8b812c4d2ff8f1333dc307f16c789c97929af))
* update Rust crate zip to v9 ([dd4b09c](https://github.com/loonghao/msvc-kit/commit/dd4b09c246778a96b4becd563801f731fa1ab1c9))
* update Rust crate zip to v9.0.1 ([c98abad](https://github.com/loonghao/msvc-kit/commit/c98abaddc104c55beb92079b8d61cff8dac1c93b))


### Miscellaneous

* record rust as rustup-managed instead of an ineffective vx pin ([#184](https://github.com/loonghao/msvc-kit/issues/184)) ([0678002](https://github.com/loonghao/msvc-kit/commit/0678002c2d9aafe29ff0947bafc010ff66f5c78d))

## [0.2.18](https://github.com/loonghao/msvc-kit/compare/v0.2.17...v0.2.18) (2026-10-08)


### Features

* add selected toolchain contracts and diagnostics ([2736536](https://github.com/loonghao/msvc-kit/commit/2736536755659e5f18c064c5d2d5bcc46c3c3e19))
* add selected toolchain contracts and diagnostics ([#176](https://github.com/loonghao/msvc-kit/issues/176)) ([d94cb66](https://github.com/loonghao/msvc-kit/commit/d94cb666aef5bb1e8dc53e258097e640d82b6141))


### Bug Fixes

* authenticate manifests and fail closed on unverified inputs ([5dd2d2c](https://github.com/loonghao/msvc-kit/commit/5dd2d2ccd7329cbcd001ef2084f723b1fbe79389))
* authenticate signed Microsoft catalogs ([938e2e9](https://github.com/loonghao/msvc-kit/commit/938e2e90a22bad6675ab79258ce96f418e0f9e4a))
* **ci:** collapse duplicate WinGet installer entries after komac ([eac8e2f](https://github.com/loonghao/msvc-kit/commit/eac8e2fcff2d5d25bd18c5db765a23901b5aa89a))
* **ci:** install cargo-llvm-cov with cargo instead of the vx bridge ([71ce577](https://github.com/loonghao/msvc-kit/commit/71ce57705f75e36802af8f8d551320840e2ace72))
* **ci:** pin CI vx to 0.9.33 so the refreshed vx.lock is actually read ([dc78003](https://github.com/loonghao/msvc-kit/commit/dc780036d63884363182b8a42516136175304985))
* fail bundle validation on toolchain errors ([928a75e](https://github.com/loonghao/msvc-kit/commit/928a75e2a3add7fa61bed2ebbe801ed626365404))
* fail on invalid explicit toolchain configuration ([8fefb7f](https://github.com/loonghao/msvc-kit/commit/8fefb7ffb21a624895fec6381d0f525f7fb9a335))
* **lock:** require verified archives for source receipts ([25bf17c](https://github.com/loonghao/msvc-kit/commit/25bf17cd0a21aa46b4d26d36096a19a800885cdc))
* resolve first activated bundle compiler ([2d727c7](https://github.com/loonghao/msvc-kit/commit/2d727c7a3fd4aac585dfc001bc7586cb35106b81))
* **setup:** honour the --portable-root value and align the English DCC nav ([#166](https://github.com/loonghao/msvc-kit/issues/166)) ([d2ced83](https://github.com/loonghao/msvc-kit/commit/d2ced83d04da7409dc7ca759eabd6c93f9bbe3d7))
* validate VSIX bytes against authoritative manifest digests ([bfae7fd](https://github.com/loonghao/msvc-kit/commit/bfae7fde457857288aa79b0f935a1d7af406ea5b))
* **vs-channel:** cache unpublished channels and stop masking transport errors ([#163](https://github.com/loonghao/msvc-kit/issues/163)) ([0d5aaef](https://github.com/loonghao/msvc-kit/commit/0d5aaefceed4e7b2216815cda0bea94a7c7f2833))


### Dependencies

* update loonghao/vx action to v0.9.34 ([e876b44](https://github.com/loonghao/msvc-kit/commit/e876b446b640a0cdfbe0f2dcfd4955fb9385b08f))
* update Rust crate base64 to 0.23 ([17e2ebc](https://github.com/loonghao/msvc-kit/commit/17e2ebc9c8aff8f53ab0958b1f8a6692a146a356))
* update Rust crate redb to v4.3.0 ([650f15a](https://github.com/loonghao/msvc-kit/commit/650f15ab44e1e8c9564bd2ce785cb66a379e0301))
* update Rust crate reqwest to v0.13.5 ([9321a03](https://github.com/loonghao/msvc-kit/commit/9321a037c43e977f745b0c1a7778db72a717359d))
* update Rust crate rstest to 0.27 ([a7dca38](https://github.com/loonghao/msvc-kit/commit/a7dca3862d05a3695597d3547172464031a55165))
* update Rust crate serde to v1.0.229 ([3c25ba4](https://github.com/loonghao/msvc-kit/commit/3c25ba4baadfe07cf5d253f1a929185891c1dfb4))
* update Rust crate serde_json to v1.0.151 ([397e618](https://github.com/loonghao/msvc-kit/commit/397e6184414767b75cda1890c67394c940dcec67))
* update Rust crate simd-json to 0.18 ([3f138a7](https://github.com/loonghao/msvc-kit/commit/3f138a788180d706b4ebdffe789759f0c69ccfb5))
* update Rust crate thiserror to v2.0.20 ([30f8ffe](https://github.com/loonghao/msvc-kit/commit/30f8ffec06bab84df4ce999f55bb487bf4ff8ca6))
* update Rust crate thiserror to v2.0.21 ([0358221](https://github.com/loonghao/msvc-kit/commit/0358221f6281c14ece85d108740023455a06413d))
* update Rust crate tokio to v1.53.2 ([4876a62](https://github.com/loonghao/msvc-kit/commit/4876a626edb09aca313a9ccf628f6a9a378fa7d2))
* update Rust crate toml to v1.1.7 ([6419eab](https://github.com/loonghao/msvc-kit/commit/6419eab7c7c5ce8bcb166e665b435b6ce215d047))


### Documentation

* align documentation with the implemented contract ([467fee4](https://github.com/loonghao/msvc-kit/commit/467fee428b225c51060eed2fa27f5ec761e9f3d0))
* record integrity review and official manifest blocker ([d73ac93](https://github.com/loonghao/msvc-kit/commit/d73ac932a08c70e629eb163ea34083a4e0c8a191))
* record local integrity and toolchain validation ([4f6ff42](https://github.com/loonghao/msvc-kit/commit/4f6ff42cdc714f9831821711aeba1c2ae9a43f43))


### Miscellaneous

* drop default [settings] and refresh vx.lock ([e9c88e0](https://github.com/loonghao/msvc-kit/commit/e9c88e003c3dfda94d3fdfbd519e46b76fe7a303))
* drop the [scripts] mirror from vx.toml ([4ef726a](https://github.com/loonghao/msvc-kit/commit/4ef726a83b47d69df7e963a2348e7e327e0af48d))
* refresh vx.lock after rebase ([f09dfc7](https://github.com/loonghao/msvc-kit/commit/f09dfc7878e104676355e54067259287c0ecd004))

## [0.2.17](https://github.com/loonghao/msvc-kit/compare/v0.2.16...v0.2.17) (2026-09-21)


### Features

* **config:** portable mode and selectable configuration file ([52c7d1e](https://github.com/loonghao/msvc-kit/commit/52c7d1ebb985148b30c510ef218de8e87caa1d40))
* **vs-channel:** data-driven Visual Studio channel registry with VS 2026 support ([2e22ea9](https://github.com/loonghao/msvc-kit/commit/2e22ea9c2af21a2372c927bfec04e45650f572cc))


### Bug Fixes

* **config:** wire cache_dir into every manifest read path ([0822ada](https://github.com/loonghao/msvc-kit/commit/0822adaab681ec93a7ea0077f93878bc66cfe177))

## [0.2.16](https://github.com/loonghao/msvc-kit/compare/v0.2.15...v0.2.16) (2026-09-19)


### Bug Fixes

* honor installation directory environment override ([#146](https://github.com/loonghao/msvc-kit/issues/146)) ([1dab763](https://github.com/loonghao/msvc-kit/commit/1dab763a0dbadc5bf02db09006447d98b16aff3a))


### Dependencies

* update actions/checkout action to v7 ([#135](https://github.com/loonghao/msvc-kit/issues/135)) ([1a16c8a](https://github.com/loonghao/msvc-kit/commit/1a16c8a6ceac9c3fca629b6cd1f432fc9190cb60))
* update codecov/codecov-action action to v7 ([#127](https://github.com/loonghao/msvc-kit/issues/127)) ([da0cab7](https://github.com/loonghao/msvc-kit/commit/da0cab7a1e1cfc005cc1238b98a91c678312a0b9))
* update Rust crate anyhow to v1.0.104 ([#136](https://github.com/loonghao/msvc-kit/issues/136)) ([e0645cf](https://github.com/loonghao/msvc-kit/commit/e0645cf8a5a3a5fed979810907e97b094d188df2))
* update Rust crate askama to v0.16.1 ([#145](https://github.com/loonghao/msvc-kit/issues/145)) ([f767979](https://github.com/loonghao/msvc-kit/commit/f76797970c0922845042a427474cac1001e8ada0))
* update Rust crate async-trait to v0.1.92 ([#143](https://github.com/loonghao/msvc-kit/issues/143)) ([fd5e235](https://github.com/loonghao/msvc-kit/commit/fd5e235dec0b975adaf1ebb82dd4e29170ac0d36))
* update Rust crate axoupdater to v0.10.2 ([#148](https://github.com/loonghao/msvc-kit/issues/148)) ([f9b968f](https://github.com/loonghao/msvc-kit/commit/f9b968f7e4851c943608f434337c72299e04a7d5))
* update Rust crate clap to v4.6.7 ([#140](https://github.com/loonghao/msvc-kit/issues/140)) ([ef53907](https://github.com/loonghao/msvc-kit/commit/ef53907a55e963da73a1ce00dd0eb3e3e9bdcac2))
* update Rust crate futures to v0.3.34 ([#149](https://github.com/loonghao/msvc-kit/issues/149)) ([9dc6dd3](https://github.com/loonghao/msvc-kit/commit/9dc6dd359ca2124c06be0401785fab3397114154))
* update Rust crate indicatif to v0.18.6 ([#137](https://github.com/loonghao/msvc-kit/issues/137)) ([e633ca2](https://github.com/loonghao/msvc-kit/commit/e633ca22cb37502e65465af782a7fa68bedbe29e))
* update Rust crate sha2 to 0.11 ([eef8541](https://github.com/loonghao/msvc-kit/commit/eef8541fef87833f4b06df619b9ebcb2379d83f4))
* update Rust crate tokio to v1.53.1 ([#141](https://github.com/loonghao/msvc-kit/issues/141)) ([c7d7421](https://github.com/loonghao/msvc-kit/commit/c7d742128d64e30e68032541d6556b4012f22b25))
* update Rust crate toml to v1.1.6 ([#139](https://github.com/loonghao/msvc-kit/issues/139)) ([eb7e113](https://github.com/loonghao/msvc-kit/commit/eb7e11397c3deaf7c4e9bef4cd135275a7652a45))

## [0.2.15](https://github.com/loonghao/msvc-kit/compare/v0.2.14...v0.2.15) (2026-06-10)


### Bug Fixes

* harden vs install and self-update ([#133](https://github.com/loonghao/msvc-kit/issues/133)) ([c8b213c](https://github.com/loonghao/msvc-kit/commit/c8b213c49f1a1c3a04e70acbcb20d8bf08780d03))

## [0.2.14](https://github.com/loonghao/msvc-kit/compare/v0.2.13...v0.2.14) (2026-06-09)


### Features

* add install-into-vs subcommand for UBT toolchain discovery ([cbae2dc](https://github.com/loonghao/msvc-kit/commit/cbae2dc62425a6db1af513b9036a5681cfb38c5d))


### Bug Fixes

* **ci:** use find to locate release binary regardless of download-artifact path ([00d27d8](https://github.com/loonghao/msvc-kit/commit/00d27d817b11e9b262753ce6fc51ab15fc95bd21))
* remove emoji from all user-facing CLI output ([6f67658](https://github.com/loonghao/msvc-kit/commit/6f67658ec7e90cd000aa42aa405de53203a49ed5))
* rustfmt and clippy fixes for CI ([025ac5c](https://github.com/loonghao/msvc-kit/commit/025ac5cba0375c358ebe06d85a949b16d1de7bfe))
* use GITHUB_TOKEN/GH_TOKEN in self-update to avoid 403 rate limiting ([1bdfe09](https://github.com/loonghao/msvc-kit/commit/1bdfe099c7403e4975f0d4cfea9ebc983aedfae9))


### Dependencies

* update actions/deploy-pages action to v5 ([a1bab7a](https://github.com/loonghao/msvc-kit/commit/a1bab7a284341889bb326d929c731700f34f81fd))
* update actions/upload-pages-artifact action to v5 ([449df0f](https://github.com/loonghao/msvc-kit/commit/449df0f3e0498f15123fed5168c5b818bc819e94))
* update googleapis/release-please-action action to v5 ([d3ce0cf](https://github.com/loonghao/msvc-kit/commit/d3ce0cfdb6533a500ffae46c174cd46175fe7b4f))
* update Rust crate redb to v4 ([6f99782](https://github.com/loonghao/msvc-kit/commit/6f99782281400c310825ab792e0e4222735961fd))
* update Rust crate winreg to 0.56 ([2edcb39](https://github.com/loonghao/msvc-kit/commit/2edcb39676d8df22b8280e75edd11eafb4a497eb))


### Documentation

* add install-into-vs subcommand and UE CI integration docs ([9aec882](https://github.com/loonghao/msvc-kit/commit/9aec8821de982e8dad45ef2151bdf12c5a084dc7))

## [0.2.13](https://github.com/loonghao/msvc-kit/compare/v0.2.12...v0.2.13) (2026-06-08)


### Bug Fixes

* sync Cargo.lock with Cargo.toml to fix --locked builds ([cb0c40e](https://github.com/loonghao/msvc-kit/commit/cb0c40e863cc749980fd0210cb66099ebf05a831))

## [0.2.12](https://github.com/loonghao/msvc-kit/compare/v0.2.11...v0.2.12) (2026-06-02)


### Bug Fixes

* handle optional Windows SDK MSI extraction failures ([9316b0b](https://github.com/loonghao/msvc-kit/commit/9316b0bf2a82b6582f9aaf67c824066cf7371f2f))


### Dependencies

* update Rust crate askama to 0.16.0 ([0ec0a00](https://github.com/loonghao/msvc-kit/commit/0ec0a0076174047909f941c8ed1f7e12b0bd54f6))
* update Rust crate chrono to v0.4.44 ([d85cba5](https://github.com/loonghao/msvc-kit/commit/d85cba560379526935ac4e3f04451cdf5b9285d5))
* update Rust crate clap to v4.6.1 ([ad94bdb](https://github.com/loonghao/msvc-kit/commit/ad94bdb5c0d159f7699ce281fec1ca5bb5a8e31c))
* update Rust crate redb to v3.1.3 ([5c311e1](https://github.com/loonghao/msvc-kit/commit/5c311e17b2ffb0184eb6f4f8ba7b5d9ec7a71dd2))
* update Rust crate reqwest to v0.13.4 ([30f4297](https://github.com/loonghao/msvc-kit/commit/30f42976a84d319fcedf4e16740dab9e4b0a1a3b))
* update Rust crate serde_json to v1.0.150 ([e0dea40](https://github.com/loonghao/msvc-kit/commit/e0dea40c80e3609dfcdab478cdcc79212eb841dd))
* update Rust crate tempfile to v3.27.0 ([0392211](https://github.com/loonghao/msvc-kit/commit/03922110621cf77336ccdbf2256c06bc5d6f34bc))
* update Rust crate tokio to v1.52.3 ([358d15f](https://github.com/loonghao/msvc-kit/commit/358d15f80f7a067d36ead2a42aa3cb399903fc5b))
* update Rust crate toml to v1.1.2 ([33efdbc](https://github.com/loonghao/msvc-kit/commit/33efdbcbf298106d5686496b884558fb85b63f10))
* update Rust crate tracing-subscriber to v0.3.23 ([769fe98](https://github.com/loonghao/msvc-kit/commit/769fe988d24e8ddfa214f8e935aa629af04c8a19))
* update Rust crate zip to v8.6.0 ([d969fd7](https://github.com/loonghao/msvc-kit/commit/d969fd70d6d4e6aed80994bdcfd009b632976ff8))


### Miscellaneous

* **deps-dev:** bump rollup from 4.54.0 to 4.59.0 in /docs ([c78d7c6](https://github.com/loonghao/msvc-kit/commit/c78d7c6960cc5c6d10c16bf60e0355ff07846c32))
* **deps:** bump rand from 0.9.2 to 0.9.4 ([6e3cf72](https://github.com/loonghao/msvc-kit/commit/6e3cf72c10aa1ce50a8b83681e94b8d72bc95322))

## [0.2.11](https://github.com/loonghao/msvc-kit/compare/v0.2.10...v0.2.11) (2026-04-25)


### Features

* add dependency query module with CLI and API support ([ee9c9a3](https://github.com/loonghao/msvc-kit/commit/ee9c9a326ac5f92765f1fbdbf96a91542944bf43))
* add dependency query module with CLI and API support ([5f55046](https://github.com/loonghao/msvc-kit/commit/5f55046ba744c2e1098e97bcfe8accf8a1342665))


### Bug Fixes

* remove double-quoting in PowerShell and Bash script path substitution ([5434213](https://github.com/loonghao/msvc-kit/commit/54342131e6f489d2a0b4f96a0d0cc59fc4271609)), closes [#96](https://github.com/loonghao/msvc-kit/issues/96)
* resolve clippy derivable_impls and useless_format warnings ([52034c3](https://github.com/loonghao/msvc-kit/commit/52034c3b673a4c78e9a8c2e3b8bb61f92e364da6))


### Dependencies

* update Rust crate anyhow to v1.0.102 ([0fefa18](https://github.com/loonghao/msvc-kit/commit/0fefa181586405c228d243070f2e2b6ca77d270a))
* update Rust crate axoupdater to 0.10 ([7cc49f6](https://github.com/loonghao/msvc-kit/commit/7cc49f64002995c0b802715baf1b366a59b64fb0))


### Miscellaneous

* apply rustfmt formatting ([975b078](https://github.com/loonghao/msvc-kit/commit/975b078c07bfd8b0aa8c94a65e53bb31adae0ec3))
* **deps:** bump quinn-proto from 0.11.13 to 0.11.14 ([5c506cf](https://github.com/loonghao/msvc-kit/commit/5c506cf30cb2bed2223dccaf36fe5fe7a66f0294))
* **deps:** bump rustls-webpki from 0.103.9 to 0.103.10 ([#100](https://github.com/loonghao/msvc-kit/issues/100)) ([1fef4ff](https://github.com/loonghao/msvc-kit/commit/1fef4ffcdb5a5d5d023aad8fee54d67593f50146))

## [0.2.10](https://github.com/loonghao/msvc-kit/compare/v0.2.9...v0.2.10) (2026-02-16)


### Features

* add extensible component selection for MSVC downloads ([256a48a](https://github.com/loonghao/msvc-kit/commit/256a48acba9abc9ea3ad3e892f0a5a396833a559)), closes [#87](https://github.com/loonghao/msvc-kit/issues/87)


### Bug Fixes

* **ci:** pin vx action to v0.7.9 to fix missing binary assets ([e11edd9](https://github.com/loonghao/msvc-kit/commit/e11edd979bfb32fce0918d46a67a41320e656342))
* pin vx install in CI ([30309eb](https://github.com/loonghao/msvc-kit/commit/30309eb9296525b4cb6f9b88069c6e931ec5469b))
* use crates.io API for reliable version check ([e9e0f40](https://github.com/loonghao/msvc-kit/commit/e9e0f40ebe3a1298c05696bf4ae1cf6bd777e21b))


### Dependencies

* update Rust crate futures to v0.3.32 ([182d6e1](https://github.com/loonghao/msvc-kit/commit/182d6e1459f9fd744e9a6a198fcd8633da399074))
* update Rust crate indicatif to v0.18.4 ([6201203](https://github.com/loonghao/msvc-kit/commit/62012038467274fff051c7ee014c75ca9f49267a))
* update Rust crate zip to v8 ([c24daf1](https://github.com/loonghao/msvc-kit/commit/c24daf11d923717767df86648d957345386cfdcf))


### Miscellaneous

* add vx-usage skills for AI coding agents ([c46059f](https://github.com/loonghao/msvc-kit/commit/c46059fa2a680dc4d344d6a63269345cfb40a829))
* bump vx to 0.7.9 in CI ([de1de85](https://github.com/loonghao/msvc-kit/commit/de1de85cadeb222c21471705bd58bb7a4f0c6d54))
* use vx for CI and docs ([01c80b9](https://github.com/loonghao/msvc-kit/commit/01c80b9b6fe59b83db4cee6ba29ed5d26e35bbca))

## [0.2.9](https://github.com/loonghao/msvc-kit/compare/v0.2.8...v0.2.9) (2026-02-13)


### Dependencies

* update GitHub Artifact Actions ([54d56c3](https://github.com/loonghao/msvc-kit/commit/54d56c35f4e6641df6b797b6002c114c18475cd7))

## [0.2.8](https://github.com/loonghao/msvc-kit/compare/v0.2.7...v0.2.8) (2026-02-13)


### Bug Fixes

* resolve winget duplicate installer entry validation error ([b200632](https://github.com/loonghao/msvc-kit/commit/b20063224cf7c3e3dd87c46f23710c8a3321e058))


### Dependencies

* update Rust crate mockito to v1.7.2 ([62f859c](https://github.com/loonghao/msvc-kit/commit/62f859cd0750b3f62f3cd3bcd505c8fc81c8e90d))
* update Rust crate toml to v1 ([5f00c4a](https://github.com/loonghao/msvc-kit/commit/5f00c4a556e70bc81a6d01a07c857cd8c90d4809))


### Miscellaneous

* **deps:** bump bytes from 1.11.0 to 1.11.1 ([2a807b5](https://github.com/loonghao/msvc-kit/commit/2a807b5f8367e9eb9974f6772ab572abafc68df4))

## [0.2.7](https://github.com/loonghao/msvc-kit/compare/v0.2.6...v0.2.7) (2026-02-13)


### Features

* add GitHub Action, enhance library API with cache_manager support ([#70](https://github.com/loonghao/msvc-kit/issues/70), [#573](https://github.com/loonghao/msvc-kit/issues/573)) ([b132277](https://github.com/loonghao/msvc-kit/commit/b132277011c78a4c8729c2c2c88f42e8d6930b8a))

## [0.2.6](https://github.com/loonghao/msvc-kit/compare/v0.2.5...v0.2.6) (2026-02-13)


### Features

* add TLS backend feature flags to avoid cmake/NASM dependency on Windows ([#44](https://github.com/loonghao/msvc-kit/issues/44)) ([ee8c05f](https://github.com/loonghao/msvc-kit/commit/ee8c05f4c14f252052da06937bcd06cc0c67b62f))
* migrate self-update from self_update to axoupdater 0.9 ([3fcb74c](https://github.com/loonghao/msvc-kit/commit/3fcb74cf80365bc3861d9d7638c2a8a17708f1e0))


### Dependencies

* update Rust crate clap to v4.5.56 ([9895d6a](https://github.com/loonghao/msvc-kit/commit/9895d6a27340b81262c936161181a418bdc6c50c))

## [0.2.5](https://github.com/loonghao/msvc-kit/compare/v0.2.4...v0.2.5) (2026-01-17)


### Bug Fixes

* enable chore commits to trigger releases ([937c6b5](https://github.com/loonghao/msvc-kit/commit/937c6b5eb8def7cb0cbba05e603729ac6661a864))


### Miscellaneous

* **deps:** update rust crate chrono to v0.4.43 ([92019db](https://github.com/loonghao/msvc-kit/commit/92019dbcf4d5f50785d5c487f762d6b7ed6227f6))
* **deps:** upgrade dependencies ([66f739a](https://github.com/loonghao/msvc-kit/commit/66f739a4291c40513e554076c7df59b09b105024))
* **deps:** upgrade dependencies ([ad4ed70](https://github.com/loonghao/msvc-kit/commit/ad4ed70612219478c370049071cd2a5107edc20b))

## [0.2.4](https://github.com/loonghao/msvc-kit/compare/v0.2.3...v0.2.4) (2026-01-11)


### Bug Fixes

* **ci:** add release-tag parameter to winget-releaser to fix 404 error ([3d23c2a](https://github.com/loonghao/msvc-kit/commit/3d23c2ab0b8166fad9c6f4236c211c132f9cbf17))

## [0.2.3](https://github.com/loonghao/msvc-kit/compare/v0.2.2...v0.2.3) (2026-01-11)


### Bug Fixes

* **msi:** prevent concurrent msiexec invocations causing error 1618 ([d6aea13](https://github.com/loonghao/msvc-kit/commit/d6aea13c4f0455fe52b26608ed08a8c068cd8010))
* remove dead links and fix clippy warnings ([76cc8c7](https://github.com/loonghao/msvc-kit/commit/76cc8c7234b3e47731edc535eba76d0f5f804ebd))
* resolve lint warnings in http.rs ([54a5239](https://github.com/loonghao/msvc-kit/commit/54a523980117ee5e2fc2e98262b09baadfc82365))
* update test expectations for optimized buffer sizes and fix formatting ([dfa8989](https://github.com/loonghao/msvc-kit/commit/dfa8989036b76d047a128095769c61084b3f159d))
* use native-tls backend for reqwest ([242e454](https://github.com/loonghao/msvc-kit/commit/242e454ca5cd416eab47ecb9ea8526e51f340132))


### Performance Improvements

* add comprehensive performance optimizations for download and extraction ([e0787b4](https://github.com/loonghao/msvc-kit/commit/e0787b4d97352adfc789f55cc1845c3d5ccf85a0))

## [Unreleased]

### Performance

* **parallel-download**: MSVC and SDK packages now download simultaneously using `tokio::join!`, reducing total download time by 30-50%
* **parallel-extraction**: Package extraction now uses multi-threaded processing with `buffer_unordered`, improving extraction speed 2-4x
* **streaming-hash**: SHA256 hash computation now happens during download, eliminating a second file read operation
* **connection-pooling**: HTTP client now uses connection pooling with `pool_max_idle_per_host(10)` for better connection reuse
* **optimized-buffers**: Increased hash buffer from 1MB to 4MB and extraction buffer from 128KB to 256KB for better throughput
* **rwlock-index**: Replaced `Mutex` with `RwLock` for download index to reduce lock contention during parallel downloads

### Bug Fixes

* **msi-extraction**: Add global mutex lock to prevent concurrent `msiexec` invocations (error 1618)
* **msi-extraction**: Add retry mechanism with exponential backoff for handling system-level installer conflicts

### Documentation

* Add performance optimization guide (English and Chinese)

## [0.2.2](https://github.com/loonghao/msvc-kit/compare/v0.2.1...v0.2.2) (2026-01-05)


### Bug Fixes

* add missing CommandFactory import and update deploy-pages action version ([7584634](https://github.com/loonghao/msvc-kit/commit/7584634d414b34434bc13e8769a1b7ad53d34b7d))

## [0.2.1](https://github.com/loonghao/msvc-kit/compare/v0.2.0...v0.2.1) (2026-01-04)


### Bug Fixes

* architecture filtering for MSVC and SDK packages ([1f23da7](https://github.com/loonghao/msvc-kit/commit/1f23da73e7f7c92295b42cceafecde875805c573))
* update deploy-pages action from v5 to v6 ([0de2a0f](https://github.com/loonghao/msvc-kit/commit/0de2a0f62341b2c8277e8ac76cd686fe3e3fe256))


### Documentation

* add SDK tools documentation (signtool, rc, mt, etc.) ([5af4398](https://github.com/loonghao/msvc-kit/commit/5af4398078b29df2000a38b164ed5eecb4559ead))

## [0.2.0](https://github.com/loonghao/msvc-kit/compare/v0.1.4...v0.2.0) (2026-01-04)


### ⚠ BREAKING CHANGES

* Pre-built MSVC bundles are no longer distributed via GitHub Releases. Users must create bundles locally with 'msvc-kit bundle --accept-license'.

### Features

* add bundle command for portable MSVC toolchain creation ([f27c381](https://github.com/loonghao/msvc-kit/commit/f27c3813be71726bc7a2d6db815fd825083bbd66))
* add bundle release CI and list_available_versions API ([6884f11](https://github.com/loonghao/msvc-kit/commit/6884f119715b8a2ce90f586ca5563af65d425b2b))


### Bug Fixes

* export generate_activation_script_with_vars and fix Setup pattern matching ([f2aad74](https://github.com/loonghao/msvc-kit/commit/f2aad74a34b747aa1496a770f8a64e3f406d6906))
* remove broken has_existing_content logic that skips extraction ([9f9d5eb](https://github.com/loonghao/msvc-kit/commit/9f9d5eba44b4bb7f4725707e40bb50449d805fbe))

## [0.1.4](https://github.com/loonghao/msvc-kit/compare/v0.1.3...v0.1.4) (2026-01-03)


### Bug Fixes

* replace unreliable error test with HashMismatch test ([17af874](https://github.com/loonghao/msvc-kit/commit/17af87447e1cd4f46842f700359bad7357b42643))

## [0.1.3](https://github.com/loonghao/msvc-kit/compare/v0.1.2...v0.1.3) (2026-01-03)


### Features

* make self_update dependency optional to avoid lzma-sys conflict ([00cf2b9](https://github.com/loonghao/msvc-kit/commit/00cf2b98b2ea77c39b0fb3d0d0a6d6e16f5aa5c8))


### Bug Fixes

* **docs:** add type module to package.json for ESM support ([fcc28f5](https://github.com/loonghao/msvc-kit/commit/fcc28f5e20b5e12f818fae7e2ef4ffccbd6067f4))
* **tests:** use struct initialization instead of default() for ToolPaths ([0d4629d](https://github.com/loonghao/msvc-kit/commit/0d4629d1c98b11071da130393727c84248d69d35))


### Documentation

* add missing Chinese documentation files ([a3f217a](https://github.com/loonghao/msvc-kit/commit/a3f217a1a4c212d944ad34dcd20e106221397b3a))
* add winget and PowerShell script installation methods ([a63e9f6](https://github.com/loonghao/msvc-kit/commit/a63e9f629a23b1a7f83ad9a05b7e329ad7a2f704))

## [0.1.2](https://github.com/loonghao/msvc-kit/compare/v0.1.1...v0.1.2) (2026-01-03)


### Features

* add self-update, coverage CI, fix crates.io publish ([c318f06](https://github.com/loonghao/msvc-kit/commit/c318f06e4a3247ba8962c1a5db616ca9d9d091ad))


### Bug Fixes

* **deps:** update rust crate indicatif to 0.18 ([a3ce8c5](https://github.com/loonghao/msvc-kit/commit/a3ce8c58e8e1be3ddf9380fa9e10ed706afbec29))
* **deps:** update rust crate reqwest to 0.13 ([b479007](https://github.com/loonghao/msvc-kit/commit/b47900703e785c4ff1a2c0e771b05d1a3ae50afc))
* **deps:** update rust crate self_update to 0.42 ([c4f75a5](https://github.com/loonghao/msvc-kit/commit/c4f75a576a84b76c50196c4ae53c4b0152b61aa7))
* **deps:** update rust crate simd-json to 0.17 ([bb77b37](https://github.com/loonghao/msvc-kit/commit/bb77b37117df5ebec43a89efeec4cb041940d94f))
* **deps:** update rust crate toml to 0.9 ([0036fa8](https://github.com/loonghao/msvc-kit/commit/0036fa8c408f3783b677b98e1b01dc272126da33))
* use Release.version field instead of method ([0025c53](https://github.com/loonghao/msvc-kit/commit/0025c53af757162cdbd4340999d09206d00c0731))

## [0.1.1](https://github.com/loonghao/msvc-kit/compare/v0.1.0...v0.1.1) (2026-01-03)


### Features

* add path access API and VitePress documentation site ([7833681](https://github.com/loonghao/msvc-kit/commit/7833681948708f949bf0ea084a925a60f6c98084))


### Bug Fixes

* update tests to use new builder pattern API ([0c16761](https://github.com/loonghao/msvc-kit/commit/0c1676174686157924c19b81f90d741b851cc47d))
* upgrade to rust-actions-toolkit@v4 ([84c0812](https://github.com/loonghao/msvc-kit/commit/84c0812596bb69a4449eb3f2b267f4c0d86bd6ff))
* use rust-actions-toolkit for CI workflows ([b1cda87](https://github.com/loonghao/msvc-kit/commit/b1cda87481cfba9c0972bc59c9fda7a434e61c44))


### Documentation

* move architecture to .codebuddy/rules, update config format to TOML ([ba2e7d3](https://github.com/loonghao/msvc-kit/commit/ba2e7d37fd8e6ea1401d8ecd4f9f75ee7fd8d5c3))
* split Chinese README to README_zh.md and add comprehensive tests ([9a3a554](https://github.com/loonghao/msvc-kit/commit/9a3a554500229a65727ddd32a1eccc8e94e08ad5))
* update API examples to use builder pattern ([c89636c](https://github.com/loonghao/msvc-kit/commit/c89636c36466db2b2e96315e8f89b04c0441781d))
* update README with comprehensive CLI options and API documentation ([389c017](https://github.com/loonghao/msvc-kit/commit/389c01732291b38dcc901588350d282717a561df))
