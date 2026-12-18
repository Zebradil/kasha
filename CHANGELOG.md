# Changelog

## [1.1.0](https://github.com/Zebradil/kasha/compare/v1.0.0...v1.1.0) (2026-12-18)


### Features

* box cluster with path owners (ADR-0021) ([#238](https://github.com/Zebradil/kasha/issues/238)) ([d1c6387](https://github.com/Zebradil/kasha/commit/d1c63872cc65101e215d9eb7ecde691c0e53cdd5))


### Performance

* **mirror:** check a closure on the remote in parallel ([#232](https://github.com/Zebradil/kasha/issues/232)) ([bb7a59c](https://github.com/Zebradil/kasha/commit/bb7a59c095037d05ff5b13e84e9e62fb9b62d2dc))


### Documentation

* add ADR for box cluster path ownership ([#237](https://github.com/Zebradil/kasha/issues/237)) ([f78047f](https://github.com/Zebradil/kasha/commit/f78047f3c891b672ca3ff7f3ff4d684cf4478dc5))

## [1.0.0](https://github.com/Zebradil/kasha/compare/v0.24.4...v1.0.0) (2026-12-14)


### ⚠ BREAKING CHANGES

* **manifest:** latest alias for slashed flake ids; default flake id to host/owner/repo ([#230](https://github.com/Zebradil/kasha/issues/230))

### Features

* **manifest:** latest alias for slashed flake ids; default flake id to host/owner/repo ([#230](https://github.com/Zebradil/kasha/issues/230)) ([752f344](https://github.com/Zebradil/kasha/commit/752f344a42d75f39e2f2e3a45f386760f1eb7e22))
* **serve:** warn when pull-through runs uncapped without a remote ([#225](https://github.com/Zebradil/kasha/issues/225)) ([f8ab264](https://github.com/Zebradil/kasha/commit/f8ab264530abadb7f4b38d221b7ec7e359649c41))


### Fixes

* **manifest:** address review of the slashed-flake alias ([#231](https://github.com/Zebradil/kasha/issues/231)) ([559b901](https://github.com/Zebradil/kasha/commit/559b9015aaca6f45706955382ce4078c794cc0c2))
* **manifest:** log a skipped latest alias at debug level ([#223](https://github.com/Zebradil/kasha/issues/223)) ([94937bc](https://github.com/Zebradil/kasha/commit/94937bc59a0d6bc66b07acf773beb22a53e78ec9))

## [0.24.4](https://github.com/Zebradil/kasha/compare/v0.24.3...v0.24.4) (2026-12-11)


### Fixes

* **gc:** keep NARs that young narinfos name ([#218](https://github.com/Zebradil/kasha/issues/218)) ([12931bb](https://github.com/Zebradil/kasha/commit/12931bb6566406706641c5506e56af624ae0c7d5))

## [0.24.3](https://github.com/Zebradil/kasha/compare/v0.24.2...v0.24.3) (2026-12-11)


### Fixes

* **gc:** keep paths a manifest published mid-sweep roots ([#214](https://github.com/Zebradil/kasha/issues/214)) ([06bad4a](https://github.com/Zebradil/kasha/commit/06bad4aae3000f3062c3aaaa2f3f1a82941ea02b))


### Documentation

* show nix run as the default install tab ([#216](https://github.com/Zebradil/kasha/issues/216)) ([584ffb2](https://github.com/Zebradil/kasha/commit/584ffb29c3b3ae45e5e25371bec2bdefdfd2e6c4))

## [0.24.2](https://github.com/Zebradil/kasha/compare/v0.24.1...v0.24.2) (2026-12-10)


### Documentation

* correct prebuilt kasha platforms ([#206](https://github.com/Zebradil/kasha/issues/206)) ([ccde8d7](https://github.com/Zebradil/kasha/commit/ccde8d71e278d027845b199ba31ab1fa61cea621))
* explain direct kasha store uploads ([#208](https://github.com/Zebradil/kasha/issues/208)) ([cbdd600](https://github.com/Zebradil/kasha/commit/cbdd600150f4a28eae4bfc5099418601461d9b4e))
* list box sweep and NixOS module ([#207](https://github.com/Zebradil/kasha/issues/207)) ([b73dcec](https://github.com/Zebradil/kasha/commit/b73dceccfa4e3daea21656f7f3b376e42ba8e81f))

## [0.24.1](https://github.com/Zebradil/kasha/compare/v0.24.0...v0.24.1) (2026-12-09)


### Fixes

* **mirror:** accept owner/repo flake names in manifest keys ([#201](https://github.com/Zebradil/kasha/issues/201)) ([7c8c221](https://github.com/Zebradil/kasha/commit/7c8c22170cb77b932abe177d4b3fd200f19706d9))

## [0.24.0](https://github.com/Zebradil/kasha/compare/v0.23.0...v0.24.0) (2026-12-09)


### Features

* **sync:** run mirror-up and mirror-down in separate threads ([#199](https://github.com/Zebradil/kasha/issues/199)) ([877c0cf](https://github.com/Zebradil/kasha/commit/877c0cf922c4f12c7dfbb3d7f40707cf3e97a598))

## [0.23.0](https://github.com/Zebradil/kasha/compare/v0.22.0...v0.23.0) (2026-12-06)


### Features

* **manifest:** publish a per-group latest alias ([#190](https://github.com/Zebradil/kasha/issues/190)) ([02d4d53](https://github.com/Zebradil/kasha/commit/02d4d5301af421d0a610850bf6b911007a4196dd))

## [0.22.0](https://github.com/Zebradil/kasha/compare/v0.21.2...v0.22.0) (2026-12-06)


### Features

* **pull:** narinfo HEAD with ?lookup=1 asks the sources without fetching ([#188](https://github.com/Zebradil/kasha/issues/188)) ([d0b5e9f](https://github.com/Zebradil/kasha/commit/d0b5e9fa558026f35013432be5818af056846cb9))

## [0.21.2](https://github.com/Zebradil/kasha/compare/v0.21.1...v0.21.2) (2026-12-04)


### Fixes

* **nix:** allow local networking in the darwin sandbox ([#183](https://github.com/Zebradil/kasha/issues/183)) ([39e79f6](https://github.com/Zebradil/kasha/commit/39e79f6cf5e98d59bf881e3d4b9882c77b2081de))

## [0.21.1](https://github.com/Zebradil/kasha/compare/v0.21.0...v0.21.1) (2026-12-03)


### Fixes

* **upload:** skip the PUT of a NAR the remote already holds ([#181](https://github.com/Zebradil/kasha/issues/181)) ([210b230](https://github.com/Zebradil/kasha/commit/210b230afe20bc20a91386e329dea33761cc5fdc))

## [0.21.0](https://github.com/Zebradil/kasha/compare/v0.20.0...v0.21.0) (2026-12-03)


### Features

* **upload:** upload store paths without their references ([#178](https://github.com/Zebradil/kasha/issues/178)) ([459dc3b](https://github.com/Zebradil/kasha/commit/459dc3bc4f6907d375704dc8bf21884f0078ad3a))

## [0.20.0](https://github.com/Zebradil/kasha/compare/v0.19.0...v0.20.0) (2026-11-30)


### Features

* **remote:** OAuth bearer auth from Google ADC with auth=gcp ([f25d6a0](https://github.com/Zebradil/kasha/commit/f25d6a0df63306b9bd9c47062e316b1ac73e15b7))
* **upload:** push a file:// binary cache to the remote with kasha upload ([556f93c](https://github.com/Zebradil/kasha/commit/556f93ccbf8d6a51619c2f97cc450a98ae0ad527))


### Fixes

* bound token fetches and tighten auth=gcp detection ([e94e217](https://github.com/Zebradil/kasha/commit/e94e217f9ce79f079364a8a08e74e37c3977acac))


### Documentation

* auth=gcp for Google Cloud Storage remotes, ADR-0017 ([150e075](https://github.com/Zebradil/kasha/commit/150e07562ccdb88adc20f327eae5858b7535a892))
* kasha upload in components, objectUser rationale, fork PR gating ([e17f714](https://github.com/Zebradil/kasha/commit/e17f714cff27c1e4826aa162d432996bd299cc29))
* regenerate CLI reference for kasha upload ([95452b2](https://github.com/Zebradil/kasha/commit/95452b21ab64c0614e0558f9af66009a3131383c))

## [0.19.0](https://github.com/Zebradil/kasha/compare/v0.18.0...v0.19.0) (2026-11-25)


### Features

* **emit-manifest:** publish to a kasha box with kasha-token ([#163](https://github.com/Zebradil/kasha/issues/163)) ([3a898ed](https://github.com/Zebradil/kasha/commit/3a898ed39bcf75d7ede7255393466e485db7a4c5))

## [0.18.0](https://github.com/Zebradil/kasha/compare/v0.17.0...v0.18.0) (2026-11-24)


### Features

* **cache-push:** push to a kasha box via KASHA_BOX_URL ([#160](https://github.com/Zebradil/kasha/issues/160)) ([00c15c5](https://github.com/Zebradil/kasha/commit/00c15c53bd176b96ec8657d671c18bd38ef40c8d))


### Fixes

* **deps:** update dependency @zebradil/docs-kit to v0.12.0 ([#152](https://github.com/Zebradil/kasha/issues/152)) ([14799d9](https://github.com/Zebradil/kasha/commit/14799d9c07c628bbb46978d22276d3537502ad0f))
* **deps:** update rust crate rusty-s3 to 0.12.0 ([#153](https://github.com/Zebradil/kasha/issues/153)) ([236a41a](https://github.com/Zebradil/kasha/commit/236a41a41d61a9ef372fec094445561e7ffb12c1))

## [0.17.0](https://github.com/Zebradil/kasha/compare/v0.16.0...v0.17.0) (2026-11-16)


### Features

* **pull:** skip a failed source for a cooldown ([#146](https://github.com/Zebradil/kasha/issues/146)) ([a9029cb](https://github.com/Zebradil/kasha/commit/a9029cbeb0c63dcd283460c9e67353605aced31b))

## [0.16.0](https://github.com/Zebradil/kasha/compare/v0.15.0...v0.16.0) (2026-11-16)


### Features

* **metrics:** export version, store filesystem, HTTP and lookup latency ([#144](https://github.com/Zebradil/kasha/issues/144)) ([b5f0d6a](https://github.com/Zebradil/kasha/commit/b5f0d6a8445de916acc5e1222ca115d0956e600f))

## [0.15.0](https://github.com/Zebradil/kasha/compare/v0.14.0...v0.15.0) (2026-11-16)


### Features

* **grafana:** tabbed v2 dashboard covering the re-encoder ([#143](https://github.com/Zebradil/kasha/issues/143)) ([5a8b9a5](https://github.com/Zebradil/kasha/commit/5a8b9a5d788a7f663287e6cdb7f3d057888065a2))
* **nix:** add nixosModules.box ([#141](https://github.com/Zebradil/kasha/issues/141)) ([ff2d9a3](https://github.com/Zebradil/kasha/commit/ff2d9a362d6393aaab7e78fd2dce9e120d8856dc))


### Documentation

* use remote site.yaml schema URL ([#137](https://github.com/Zebradil/kasha/issues/137)) ([bec89f2](https://github.com/Zebradil/kasha/commit/bec89f222d5e11da16d6d6f8103562997e94d9ff))

## [0.14.0](https://github.com/Zebradil/kasha/compare/v0.13.0...v0.14.0) (2026-11-15)


### Features

* **serve:** answer health probes on a listener of their own ([d2ef41b](https://github.com/Zebradil/kasha/commit/d2ef41b5a881a99ac2ffccd5a82d6e1bf881659b))


### Fixes

* **deps:** update dependency @zebradil/docs-kit to v0.11.1 ([#134](https://github.com/Zebradil/kasha/issues/134)) ([b0f5ce9](https://github.com/Zebradil/kasha/commit/b0f5ce91111d8c96ecdcf8a376ce8181d242bc77))
* **mirror:** fill gaps only in box-retained generations ([#136](https://github.com/Zebradil/kasha/issues/136)) ([7c09f3f](https://github.com/Zebradil/kasha/commit/7c09f3fdf8716af5aad440bdb7b0a8f8be4720eb))


### Performance

* **store:** read narinfos in parallel at boot ([473d949](https://github.com/Zebradil/kasha/commit/473d949b553a9a12372dffed231b46da91a6f512))

## [0.13.0](https://github.com/Zebradil/kasha/compare/v0.12.2...v0.13.0) (2026-11-15)


### Features

* **metrics:** count NARs by encoding on disk and by arrival route ([1f6ff68](https://github.com/Zebradil/kasha/commit/1f6ff68e26b71ec2eaf1b67655954f17aa0ca4bd))
* **reencode:** re-encode stored non-zstd NARs as zstd ([5bee1fe](https://github.com/Zebradil/kasha/commit/5bee1feff6cfdb5fc722e332fcaf1f4c43ac5328)), closes [#126](https://github.com/Zebradil/kasha/issues/126)


### Fixes

* **ci:** run the NixOS VM test on x86_64-linux only ([#131](https://github.com/Zebradil/kasha/issues/131)) ([ef17288](https://github.com/Zebradil/kasha/commit/ef17288da455d1d61a1fa30118e30b7c19250a63))
* **reencode:** keep the old NAR a full grace window after the swap ([36de7e1](https://github.com/Zebradil/kasha/commit/36de7e1a6d0f50674b9d713e318888b411418e1a)), closes [#126](https://github.com/Zebradil/kasha/issues/126)


### Documentation

* record the re-encoder in ADR-0015 and the user docs ([62c2a94](https://github.com/Zebradil/kasha/commit/62c2a9472cd5399ec37af99e6179b478064cc872)), closes [#126](https://github.com/Zebradil/kasha/issues/126)

## [0.12.2](https://github.com/Zebradil/kasha/compare/v0.12.1...v0.12.2) (2026-11-15)


### Fixes

* **grafana:** cap the failure-ratio axis at 100 % ([71b5935](https://github.com/Zebradil/kasha/commit/71b59350fede64db16ae9dea7211e7a82504a730))


### Documentation

* push to the box with zstd, not Nix's xz default ([#125](https://github.com/Zebradil/kasha/issues/125)) ([d31de25](https://github.com/Zebradil/kasha/commit/d31de2579cb0dfe1f6fde30b417be04744983c1f))

## [0.12.1](https://github.com/Zebradil/kasha/compare/v0.12.0...v0.12.1) (2026-11-15)


### Fixes

* **grafana:** readable age buckets, box GC under the remote row, steadier ratios ([f4ca740](https://github.com/Zebradil/kasha/commit/f4ca740bd82d01937767359976f8d0cd5815cc6f))

## [0.12.0](https://github.com/Zebradil/kasha/compare/v0.11.0...v0.12.0) (2026-11-15)


### Features

* **grafana:** dashboard for several boxes, pull-through and the cap ([d7af35b](https://github.com/Zebradil/kasha/commit/d7af35b1cac8c422752e620df433638d8e424727))
* **metrics:** export the unlisted cap as kasha_unlisted_max_bytes ([db128af](https://github.com/Zebradil/kasha/commit/db128afd25ad46c8a7509665239f6d589d218fb1))

## [0.11.0](https://github.com/Zebradil/kasha/compare/v0.10.0...v0.11.0) (2026-11-15)


### Features

* never expire release-tag generations (ADR-0014) ([#118](https://github.com/Zebradil/kasha/issues/118)) ([166e4be](https://github.com/Zebradil/kasha/commit/166e4bef37aeb0d22d324fdffefa1ba6b9a472fb))

## [0.10.0](https://github.com/Zebradil/kasha/compare/v0.9.0...v0.10.0) (2026-11-15)


### Features

* evict unlisted paths least recently used first under a size cap (ADR-0013) ([#117](https://github.com/Zebradil/kasha/issues/117)) ([75bbeec](https://github.com/Zebradil/kasha/commit/75bbeec11dada1e0573fdf1b6b67de95df2a8b2a))
* pull-through on a narinfo miss (ADR-0011) ([#114](https://github.com/Zebradil/kasha/issues/114)) ([d25f586](https://github.com/Zebradil/kasha/commit/d25f58678995497414aa44e23f5999193d8be609))
* **pull:** store pulled-through NARs as zstd (ADR-0012) ([#115](https://github.com/Zebradil/kasha/issues/115)) ([b6e2431](https://github.com/Zebradil/kasha/commit/b6e2431837576ab8476a2ef97104952c961ef2a5))


### Fixes

* **deps:** update rust crate rusty-s3 to 0.11.0 ([#98](https://github.com/Zebradil/kasha/issues/98)) ([38a7a19](https://github.com/Zebradil/kasha/commit/38a7a19a63d97664341450c30138dbe6e8aef2d9))
* **remote:** accept ListBucketResult in GCS's XML namespace ([#112](https://github.com/Zebradil/kasha/issues/112)) ([7386ea3](https://github.com/Zebradil/kasha/commit/7386ea3a22f098691bb4c6fad90eecd50223674b))


### Documentation

* **adr:** record optional pull-through mode (ADR-0011) ([#111](https://github.com/Zebradil/kasha/issues/111)) ([dee29c5](https://github.com/Zebradil/kasha/commit/dee29c5e2eb48ec56b0d713b56b161c9a45579da))
* **agents:** add deferred triage label ([8350f00](https://github.com/Zebradil/kasha/commit/8350f002a698811a3e469e76f6ef673f75c4594c))
* **agents:** refresh skill config, rename CONTEXT.md to GLOSSARY.md ([56e98db](https://github.com/Zebradil/kasha/commit/56e98db27c51be1df3e2f268abed5f54bcf1445c))
* count docs site visitors with Umami ([#103](https://github.com/Zebradil/kasha/issues/103)) ([7a4548e](https://github.com/Zebradil/kasha/commit/7a4548e400ad9f31c5cbf7ab2d140620b485fdd8))
* install docs-kit from npm ([#106](https://github.com/Zebradil/kasha/issues/106)) ([0ba6c93](https://github.com/Zebradil/kasha/commit/0ba6c93ff3b98c25c6383671a884f0b9ff19514e))
* publish docs of past releases with docs-kit 0.11.0 ([#113](https://github.com/Zebradil/kasha/issues/113)) ([3f7ba96](https://github.com/Zebradil/kasha/commit/3f7ba96d070336c26ef1e86d8673adf58cb75997))

## [0.9.0](https://github.com/Zebradil/kasha/compare/v0.8.0...v0.9.0) (2026-10-09)


### Features

* **gc:** expire stale retention groups, add kasha ls, parallel manifest reads ([#86](https://github.com/Zebradil/kasha/issues/86)) ([4817194](https://github.com/Zebradil/kasha/commit/4817194871baf4daffb280a431946fefc8165094))

## [0.8.0](https://github.com/Zebradil/kasha/compare/v0.7.0...v0.8.0) (2026-10-06)


### Features

* metrics and dashboard panels for generation freshness, NAR throughput and NAR age ([#83](https://github.com/Zebradil/kasha/issues/83)) ([978f434](https://github.com/Zebradil/kasha/commit/978f434bf0b1c9472cb47840c23af77c54314a63))

## [0.7.0](https://github.com/Zebradil/kasha/compare/v0.6.0...v0.7.0) (2026-10-05)


### Features

* ship a Grafana dashboard for the box metrics ([#82](https://github.com/Zebradil/kasha/issues/82)) ([55b62bc](https://github.com/Zebradil/kasha/commit/55b62bc7ebcf61414dc8b6e5abcef19f0b9f988c))


### Fixes

* **deps:** update docs-kit to v0.5.0 ([#81](https://github.com/Zebradil/kasha/issues/81)) ([75913cb](https://github.com/Zebradil/kasha/commit/75913cb8226e2ca31917c5a290c399a81f70a7ec))


### Documentation

* fill the new landing layout fields ([#77](https://github.com/Zebradil/kasha/issues/77)) ([e28a63e](https://github.com/Zebradil/kasha/commit/e28a63e3a981e2ad313980833ae249bf03690773))

## [0.6.0](https://github.com/Zebradil/kasha/compare/v0.5.0...v0.6.0) (2026-10-02)


### Features

* add `kasha sweep` for an on-demand box GC sweep ([#70](https://github.com/Zebradil/kasha/issues/70)) ([c56aae6](https://github.com/Zebradil/kasha/commit/c56aae6b4e3bd1c8d0b96c8b376640d5ae851f4d))
* **emit-manifest:** file pull request generations under one pr branch ([#75](https://github.com/Zebradil/kasha/issues/75)) ([bed6589](https://github.com/Zebradil/kasha/commit/bed6589bab15a55a76686df6416eda3b49f096ef))

## [0.5.0](https://github.com/Zebradil/kasha/compare/v0.4.0...v0.5.0) (2026-09-30)


### Features

* add --version flag and verify docs install commands ([#71](https://github.com/Zebradil/kasha/issues/71)) ([7298edd](https://github.com/Zebradil/kasha/commit/7298eddb733e06311ad26eb7b61eddf5cf56db09))
* serve Prometheus metrics at /metrics ([#69](https://github.com/Zebradil/kasha/issues/69)) ([a1a9854](https://github.com/Zebradil/kasha/commit/a1a98544076feefd461631fec4084fab830db0c4))


### Documentation

* bootstrap docs-kit site and close docs audit gaps ([#60](https://github.com/Zebradil/kasha/issues/60)) ([9b012b8](https://github.com/Zebradil/kasha/commit/9b012b8c698cc4c75d3e8620c0a0805a2a534bfe))
* new site design with porridge theme and stir logo ([#72](https://github.com/Zebradil/kasha/issues/72)) ([80985bc](https://github.com/Zebradil/kasha/commit/80985bc6e0826ecc3371946f6f21793a177c326a))
* prune todo.md to open investigations ([#68](https://github.com/Zebradil/kasha/issues/68)) ([906cd30](https://github.com/Zebradil/kasha/commit/906cd308e21ac9e86748503140680a9805ef9695))

## [0.4.0](https://github.com/Zebradil/kasha/compare/v0.3.1...v0.4.0) (2026-09-14)


### Features

* name signer keys when rejecting a narinfo ([f0be64a](https://github.com/Zebradil/kasha/commit/f0be64a19740bbe37e2f109bce4ef046af219947))

## [0.3.1](https://github.com/Zebradil/kasha/compare/v0.3.0...v0.3.1) (2026-09-14)


### Fixes

* accept content-addressed narinfos without a signature ([482dd1f](https://github.com/Zebradil/kasha/commit/482dd1f468c085ae4a87a2bf7aadc11a64aac6bb))
* bound box memory and stop sweep crash loop ([d7d7484](https://github.com/Zebradil/kasha/commit/d7d74840dc4c2624086ae4b2d90b445143121baf))

## [0.3.0](https://github.com/Zebradil/kasha/compare/v0.2.0...v0.3.0) (2026-09-06)


### Features

* push with zstd, read the cache URL from a variable ([#42](https://github.com/Zebradil/kasha/issues/42)) ([b5aa903](https://github.com/Zebradil/kasha/commit/b5aa903a2be8b1d1f34fe4669c21d20a3ffabb9f))

## [0.2.0](https://github.com/Zebradil/kasha/compare/v0.1.0...v0.2.0) (2026-09-05)


### Features

* publish a per-platform kasha binary consumers can substitute ([#37](https://github.com/Zebradil/kasha/issues/37)) ([5b15330](https://github.com/Zebradil/kasha/commit/5b153300f6f22e4929eb4a63b4550a43fc5e0f86))
