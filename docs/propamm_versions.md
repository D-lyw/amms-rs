# propAMM 合约版本指纹与升级识别

> 目的：本地 quote 公式是从具体 runtime bytecode / trace 逆向出来的，不是对
> “协议名”永久成立。**任何核心合约的 bytecode hash 变化，都必须视为潜在升级，
> 重新跑该协议的对比验证；不能只因为地址没变就继续用旧公式。**
> 本文件是 2026-12-25 的统一补录；Kipseli 的完整版本表见
> [`kipseli_prop/protocol.md`](kipseli_prop/protocol.md) §1.1。

## 0. 怎么用指纹

- **runtime code hash** = `keccak256(bytes(eth_getCode(address, block)))`。
  不是 creation bytecode hash，也不是交易 hash。
- 记录时同时写 `chain / 地址 / 锚点 block / code len / hash / 是否 proxy`。
  **proxy 必须另外记录 implementation 地址和 implementation codehash**；
  proxy 自己的 codehash 不变时，implementation 仍可能被升级。
- 快速检查：
  ```bash
  cast code <ADDR> --block <BLOCK> | cast keccak
  # EIP-1967 implementation slot（若有）
  cast storage <ADDR> 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc --block <BLOCK>
  ```
- hash 变化可能只是重编译/metadata 变化，也可能是逻辑改动；**变化本身是重审触发
  条件，不是“一定坏了”的证明**。至少重跑该模块的 `cargo test --lib <protocol>`
  和对应 fork / live 对拍。
- 锚点、地址、hash 发生变化后，同步更新本表与对应协议文档的“版本指纹”段。

## 1. Ethereum 主网（chain 1）

以下 hash 在 **block 26705588**（2026-12-25）核对；并在各自历史验证锚点复核过
（除 BinaryFi 的异常见 §2）。

| 协议 | 分析/验证锚点 | 核心合约（地址） | runtime codehash | len |
|---|---|---|---:|---:|
| Fermi | 26678637 | Oracle `0x10e1A2b624e14ac59426199E520320313a98b0bE` | `0x4187f702363d2fdf0bdb41e09cbce6a80a2c1c5444f3f7dd506dd7e4cc45f0dc` | 21746 |
| Fermi | 26678637 | Router `0xF6d5b2FefeC7B420d9990b95790ADFD3D4c4F977` | `0x7b309d240875f4c0767cb5834a8c580f74de2f0b509068c3e83aa65321f39a54` | 9195 |
| Fermi | 26678637 | Vault `0x585d44727129B9C69791B10238Ca605932938B4F` | `0xaceaafcc9b2510c0679c18e1890fe76774d80021af1d4079bc4f792358108896` | 5914 |
| Stelaxis | 26697956 | Venue proxy `0x77047af6cd8f7f84d96a020a2833d24916b75fde` | `0x18f95d772587f01e910a390c7b48d767fbfa7726584405e8277da572b72f9386` | 87 |
| Stelaxis | 26697956 | Venue impl `0x5922cad27c88e4d9d8701a2706229072768a707a` | `0x3c862f988d985ad57bace1d9d1d659ec37b946f7c8decf260ae5fb8865e95c79` | 12325 |
| Stelaxis | 26697956 | Oracle `0x07f04d0346a8b8584d4c35d88b4af42de34d8e71` | `0x98ac3ce95feebea3451fa8e65986ff39f2bc54f72ead8e631d3565f64982d9ff` | 14585 |
| Tempest | 26698264 | Venue proxy `0x00000003f1ec2379e79F58E12EC6C4F51Ee92149` | `0xe3ba9f0394a55d86a16b5772eae40192554052d4906bb37d3ae25cca66bdd4ad` | 130 |
| Tempest | 26698264 | Venue impl `0xc9542634de8621774ff11f7c4e972f5a0ec8e0c2` | `0xe2615b7de2b13b48c200a788b779f061fadc88f624aff4a0b0a68b0b847989ce` | 18594 |
| Tempest | 26698264 | Vault proxy `0xC9d748e601d9984A43Da0b80E5b91dc28d31d9fB` | `0xe3ba9f0394a55d86a16b5772eae40192554052d4906bb37d3ae25cca66bdd4ad` | 130 |
| Tempest | 26698264 | Vault impl `0xd0ad4810f2496c085ce3bbc02b1ad76a181996b5` | `0xa63a9a077cbce3f246d2690d204a67fb2ec7cd1cfd318d0b5cb50990ef3c22df` | 5420 |
| Kipseli | 26700137 / 26705255 / 26705588 | Wrapper `0x71e790dd841c8A9061487cb3E78C288E75cE0B3d` | `0x0e49b5535b70ad8efcd7c0f074e9c3bb32807d1e3b0356989153610f2442edbd` | 3279 |
| Kipseli | 同上 | PropAMM `0x5CDbE59400Cc2EFDCC2B54acca4a99FE00dD588c` | `0xb3d3479518d17295da6eaec6a2f9c7adb6d4b68282068d5eeb797aa2b641ce4e` | 4440 |
| Kipseli | 同上 | QuoteWrapper `0x054F0377e07d2F460151F935Dffc4D880017E63a` | `0xee18e79b7313a76c796a74495a408eaef83d69a120dbb055901bde71b99151dd` | 5274 |
| Kipseli | 同上 | QuoteEngine `0xC9A956B5196DFe110DEBE8781857Bc8B97d32091` | `0x6e3812b45a8cea68bfc666a3bfaaff6b633c35368a57c643341d6f2427e508a3` | 11515 |
| Kipseli | 同上 | Adjuster `0xAF09ADC07FF86a11F22ade44565F1E2C019e8B8C` | `0x5876cc10a8e2a9590b459805a2858324b45efcd11d8bfee3ff33be242cdd0b90` | 6515 |
| Kipseli | 同上 | Vault `0xBEEB9EEE061925CC6d2122f05a4e6536f0feb000` | `0xd7d408ebcd99b2b70be43e20253d6d92a8ea8fab29bd3be7f55b10032331fb4c` | 171 |
| Goliath | 26693492 / 26705743 | Router `0x4367985A63063fc970b009c6E599e9225181f551` | `0xe3dfb475308cc6f75387b72e95be6eb958849ca79ac6df51ba0f49f6455b3b7c` | 8562 |
| Goliath | 26693492 / 26705743 | Updater `0x3bfd45d8b30948beea1610f8338a4076c88cba62` | `0x0c9a87f7bff09f0bd0f535cac599f31ca50d52684bdc72dbc483092bd5a831d2` | 936 |
| Goliath | 26693492 / 26705743 | Vault USDC/WETH `0x93bf01ce743579f928d30d05695824886bd5f37a` | `0x6ebb800cea5aabdd95935c1045899a656d02f21090bd9ff774853596432e6f61` | 4579 |
| Goliath | 同上 | Vault WETH/USDT `0x0251960c811980893bae0ae4a144cfd7c509c569` | `0xffa0f1d262e51565ca39faf358d626ef03a7b053cb3a42af832c34fe61c58a3e` | 4579 |
| Goliath | 同上 | Vault WBTC/USDC `0x0c6282be8b475e8c13a81c32a7dae00c4f79c92a` | `0xc16eb89cacedd439b36b763d8a5111fa115bff35140141526efd873e889762d4` | 4579 |
| Goliath | 同上 | Vault WBTC/USDT `0x17167ac4dbf5577bad9751b8a5a3c29c9ba04285` | `0x86c7dfaebf6fd0bda2e556c47f608e61916add75603adde3fdc297b64f412319` | 4579 |
| Goliath | 同上 | Engine USDC/WETH `0x5f16633c2a621e22ca7eb3e77458fa748b14fab4` | `0xbc5f37fb3e892dce631af6fbc9e3dfdd5986d4b0282c45dc896efd2d77b6a110` | 4622 |
| Goliath | 同上 | Engine WETH/USDT `0xb0b0c665e91c77caf6c593552392ca0de7f31c79` | `0x7302514d0ec0e85bc246578ea87d002e3e787f3a670f98492f962c43b6b72b76` | 4582 |
| Goliath | 同上 | Engine WBTC/USDC `0xf7a7f3ddf45460ecc8d84a5b55547c8abd6656e0` | `0xc8985a3ec24035f1fd79aac896bc497028ad23613af84a402cfaf9aa135eb093` | 4630 |
| Goliath | 同上 | Engine WBTC/USDT `0x1ed30d91ba249d922146ef725f723480c480dd94` | `0x115a1add1fbd34376487f95435b3cb697b20b19ebd97e066b1a80a62da9b3727` | 4630 |
| bopAMM | 26700465 / 26713627 | BopAmm `0xB09AAA8933626d7E4C48D65dAd2D77021CFBCA9a` | `0xbae2a8ec2d449ec965078332fda882eec8d2097ea034a177cc2860a7b43e46d0` | 7453 |
| bopAMM | 同上 | BopAmmRouter `0xB098881c587f623FAC85eAe60809bEE7A174CeE7` | `0xde103bb02cee9fe6e60ead1a1d9d7d079d4ff0ba751afbd817fa74dd92da6417` | 5404 |
| bopAMM | 同上 | Pricing `0xb09999a44e3240193193be9dd99cc73c8cc945a6` | `0xbb16459ebfa29a02df6e294c624a56a5081e170a7f91c90650f04ca5b56b3dba` | 16621 |
| TaurusFi (Tokka) | 26714510 | Venue proxy `0x20861433D9119B866EEB398cb1AD46652A3cF953` | `0x8f3b705f4016cb6924af63ed5c876a120e1657a5f1c3e5124f5d1a4b538baee9` | 141 |
| TaurusFi (Tokka) | 同上 | Venue impl `0xd38dcbd8d6bf595aabb07351c5e4e26167a2e649` | `0xf20a1748e9f4495c50dd02e55d9d143137090913e62ce6dc77b91470896f729a` | 17641 |
| TaurusFi (Tokka) | 同上 | PricingEngine `0xda757fcb5c2bb22a2ff88f2b50c3792f26c702d2` | `0xe084d4874be4d5c4482faa94a5d890c8b68a8cfd5b9064b0b7a0f7fe30897cef` | 13087 |
| TaurusFi (Tokka) | 同上 | Vault `0x8b2833425d751c1fbfb5c6d43d209ff9b366439e` | `0x78500c165e6e18afc4cafa9f2117fb4af567273c265a390e8bf28f1200d7f12e` | 4052 |
| Jolt | 26707280 | Venue impl `0x105ea6d54b724890496a69948ed55636c721a140` | `0x2a6739eab37f95c3162632c17053af1ab59341ee5dfae8d1fc7f1670d1d0461e` | 23047 |
| Jolt | 同上 | Registry `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` | 4085 |
| Jolt | 同上 | Vault `0x43f3c2464359f30025fa0374a0f080a7e24aafa8` | `0x6cc0ac7c7ce798f2c10a333c81be31fb1c0ad8d0dff1143bc09fd3530af9be87` | 24566 |
| shared | 26678637 / 26705588 | PrioUpdateRegistry `0xDa7AfEeD021EAFC1c1Af9C362dE477DaD0396B81` | `0xcc6b013888e9bc9bb487c5301fff645b5d91007cf88053d145963921f6e2d026` | 4085 |

补充：
- TaurusFi（Tokka）锚点 block 26714510：Venue 是 EIP-1967 proxy（impl slot =
  `0xd38d…e649`，与 2026-12-25 的 0xd38d 记录一致）；venue impl、PricingEngine、
  Vault **都未 verified**（Sourcify 无 match），因此 codehash 是唯一的升级信号。
  `getPool/getLiquidity/getParams` 来自 PricingEngine；`0x794dfa50` 返回的
  `0x335b5ed40240e407fb610e63df899d26eede7f7b` 尚未解释（code size 相同于
  PricingEngine，但 `getPool` revert）。只检查 proxy hash 不足以发现升级。
- bopAMM 是 2026-12-26 补齐并已实现（`src/propamms/bopamm_prop/`）：BopAmm Sourcify exact_match (matchId 51111361, solc 0.8.24 viaIR cancun)；Pricing/Router 未 verified。旧一代地址 `0xB09AaA…Dd76`/`0xB099…D03C` 不要用（codehash 不同）。当前 WETH lane 是多 maker（numSlots 4/5），不是前期文档的单 maker numSlots=2；详见 `bopamm_prop/protocol.md`。
- Kipseli 的核心逻辑合约没有 EIP-1967 implementation slot（wrapper/propAMM/
  quoteWrapper/quoteEngine/adjuster/vault 均为 direct）。共享可选 `PropAMMRouter`
  (`0x4ddf...75e1`) 是 proxy：proxy hash `0x14d841456cb8f422abd2cda024e6cc2c50e08831e4a28564966ed5fabdbc1b9c`
  (176B)，impl `0xe9fdd8b289f15d2df097cf40780bf0592c226870` hash
  `0xf2436a025618834a76e4bc4250eec3fccf53b989a7cbe829ed9a6c6db34977c8`
  (21043B)；它不参与 quote 数学。
- Tempest/Stelaxis 的 venue 是代理；只检查 proxy 本身的 hash 不足以发现实现升级。
- 公共 PrioUpdateRegistry 的 `0xcc6b...` 在 Fermi/Tempest/Stelaxis 的早期验证
  块与 26705588 都一致。
- Kipseli 的源码/元数据细节（Sourcify exact_match、solc、creation tx）见
  [`kipseli_prop/protocol.md`](kipseli_prop/protocol.md) §1.1。
- Goliath 的 `GoliathAMM` 经 Sourcify verified source（`Main_PropAmmV2.sol`，
  solc 0.8.37）；Vault/PriceEngine/Updater 未验证。Goliath 的 WBTC/USDT engine
  是 `0x1ed30d91ba249d922146ef725f723480c480dd94`（早期记录的 `…dd940`
  多一位）；地址/字节码/hash 在 26693492 与 26705743 均一致。

## 2. XLayer（chain 196）

以下是 2026-12-25 核对（当前 head block `79411118` 时的代码，与锚点块对比）。

| 协议 | 锚点块 | 核心合约（地址） | runtime codehash | len | 结论 |
|---|---:|---|---|---:|---|
| Caliber | 66309105 / 79411118 | Engine `0x154586B2479b9a11e3d4db90024Dc0e26F097312` | `0x7427cb26ede13aeb491643ba904fef7386f94bbb73c56ce78ef6673f45a8a618` | 22042 | 两锚点一致 |
| Elfomo | 69452472 / 79411118 | Router `0xf0f0f0F0FB0d738452EfD03A28e8be14C76d5f73` | `0x77e8a37f1ac5d18f18180099db4f625971512f38fdabe54eda56e70a9d05c802` | 4338 | 两锚点一致 |
| Elfomo | 69452472 / 79411118 | Factory impl `0x406644607f87ecf0adc4c0c9c64705a9de1c5e31` | `0x1bbef0ded71f25302d1fe5d72ee17fb5498ccf6470e611286c4388ee7aee5b2f` | 5389 | 两锚点一致 |
| Elfomo | 69452472 / 79411118 | Vault proxy-clone `0xbb1b19f138db3925883a96ff7a304277460e0c99` | `0xd7d408ebcd99b2b70be43e20253d6d92a8ea8fab29bd3be7f55b10032331fb4c` | 171 | 两锚点一致 |
| BinaryFi | 68366610 / 79411118 | Router/pool `0x4a8e34cfe4f643132e8de0e9752054a9ac862816` | `0x4081fd24cda1ed9986beb03dca1c17725fe606b50e3c36529b9d50802997a638` | 4562 | 见下警告 |
| BinaryFi | 68366610 / 79411118 | Engine `0x6558dbe4c1bb50ed881e54105242491d03a98118` | `0xb88879ba84a037eedccdfff9434b12c63110478784fe873665eb2e32ebf8f8ef` | 15281 | 见下警告 |
| BinaryFi | 68366610 / 79411118 | Vault `0x9b169052Ee1569Ec5bDF51DbF48D2962526cF6D9` | `0xd7d408ebcd99b2b70be43e20253d6d92a8ea8fab29bd3be7f55b10032331fb4c` | 171 | 两锚点一致 |

> **BinaryFi 文档旧锚点已不成立（需要维护者处理）**：`docs/binaryfi_prop_internal.md`
> 写的“新引擎锚点块 `0x402f480 = 67302528`（2026-08-07）”在两个核心地址上
> `eth_getCode` 为 **empty**。该地址首次出现代码在 block **68366609/68366610**
> （2026-08-19 10:34 UTC），与文中的“2026-08-19 迁移”一致。旧文档的公式来自
> 迁移后的当前字节码（hash 如上），但旧 anchor 不能当当前验证基线；后续引用/
> fork 测试应改成 ≥68366610 的块并重跑。此条是补录 fingerprints 时发现的既有
> 文档问题，未改 BinaryFi 实现。

## 3. Kipseli 的源码级信息（2026-12-25）

- Wrapper：Sourcify `exact_match`，`matchId=34104025`，`verifiedAt=2026-06-22T15:58:59Z`，
  source `src/KipseliPropAMMWrapper.sol`，solc `0.8.28+commit.7893614a`，
  optimizer runs 200，EVM version `prague`；creation tx
  `0x398d749c422317d7f77e5bbe236dc8f8d3dd02e966d510e0d2b62529f19963c1`
  block `25237982`。
- PrioUpdateRegistry：Sourcify `exact_match`，`matchId=51121980`，
  `verifiedAt=2026-09-16T13:31:45Z`，source `src/PrioUpdateRegistry.sol`，
  solc `0.8.28+commit.7893614a`，optimizer runs 200。
- `quoteEngine` / `quoteWrapper` / `adjuster` / `propAMM`：无 verified source；
  逻辑来自 trace/反编译，并以 wrapper.quote / adjuster / engine 的逐位对拍固定。
  其 bytecode metadata 尾部可见 compiler 0.8.30 (quoteEngine/adjuster) /
  0.8.28 (propAMM/quoteWrapper)；这只作辅助指纹，不能当源码证明。
