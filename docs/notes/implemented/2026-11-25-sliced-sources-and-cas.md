# 切片下载源：虚拟包、合并窗口、拆包产物与压缩帧复用

Status: implemented

## Problem

只有一个离线安装包 URL 时，安装器按包内索引对整包做 HTTP 206 读取。这种源要求整个包是一个文件：单文件超过 CDN 上限就放不上去（部分 CDN 的单文件上限为 256MiB、400MiB 或 512MiB），也不能让调度器把不同区段交给不同节点。大文件只能走一个节点、一个请求。

切片要求所有节点上同一区段的字节完全相同。拆出来的块存进跨版本共享的目录后，块名决定它能否被后续版本复用。内容不变的大文件，只要压缩器版本或参数变化，压缩字节就会变；不做处理时，每次换代都要把这些文件重存一份。

已发布的客户端只认安装包：按文件 hash 查包内条目，每个条目是一个 zstd 帧。新客户端读切片源时，旧客户端仍要能从同一次构建产出的安装包更新。

## Decision

### 虚拟包与 extent

切片源的逻辑模型就是安装包本身，称为虚拟包：一个确定的字节串，坐标与安装包相同，`index`、`installer_end` 与合并窗口全部使用这套坐标。规划器、DFS2 范围申报与执行器都只认虚拟包坐标，不感知物理存储。

物理存储由 extent 描述：`{offset, len, phys_offset, path}` 把虚拟包的 `[offset, offset+len)` 映射到 `path` 文件内从 `phys_offset` 开始的字节。extent 按逻辑偏移升序排列、互不重叠，覆盖所有会被客户端读取的区段（头区、合并窗口与窗口外文件的 payload；窗口外文件的 TLV 头不在 extent 内）。

- 静态 HTTP 模式：客户端读取 `{ver}.json`，自己把逻辑区间映射成 `{base}/{path}#range=...`，`base` 是重定向之后实际返回文档的目录（[`apply_extent_doc`](../../../native/session/source.rs)）。
- DFS2 模式：映射在服务端按请求完成，相当于动态的 extent。客户端只拿 `{index, metadata, installer_end}`，DFS2 不需要了解安装器内部结构，只需要知道一个文件被拆成多个区段。

两种模式消费同一份 `split` 产物。DFS2 是纯分发器，与安装包唯一的耦合是提前读取 metadata 来减少往返。

### 物理窗口：`#range=` 片段

服务端签发的 URL 可以带 `#range=start-end` 片段（[`fragment_range`](../../../native/utils/url.rs)），用来固定节点上的物理窗口。片段存在时，Range 头、`Content-Range` 核对与期望长度改用这个物理窗口，insight 记录的区间仍保持逻辑区间；片段不上线路，其他片段键照常生效。`#range=0-` 表示请求恰好覆盖整个物理文件：不发 Range 头，期望 200，响应体长度等于请求长度。片段格式错误时忽略，退回逻辑区间。

静态 extent 模式下，只有映射后的物理起点为 0（请求落在 extent 起点且 `phys_offset == 0`）、长度等于 extent 长度，且没有其他 extent 引用同一路径更后的区段时才用 `#range=0-`（[`extent_url`](../../../native/session/source.rs)）。

### 合并窗口：`data_split_hint`

包内 metadata 的 `data_split_hint` 列出允许跨块合并的窗口 `[start, end)`，坐标以 `data_end`（`\0META` 结束位置，即数据区起点）为 0，升序、不重叠（[`RepoMetadata`](../../../native/utils/metadata.rs)）。`None` 表示整个数据区可以自由合并，`Some([])` 表示禁止任何跨块合并。

pack 按桶序 `[1,2,3,0,4]` 落盘（未变小文件、变化小文件、小补丁、大文件、大补丁），小文件与小补丁桶连续的区段成为窗口，大文件与大补丁在任何窗口之外（[`split_hint`](../../../builder/src/pack.rs)）。单个窗口不超过 `--max-window-mib`（默认 480），应设为部署 CDN 的单文件上限。

客户端的规则只有一条，与窗口内容无关：合并组不跨窗口边界，跨边界的区间沿边界切开（[`cut_at_windows`](../../../native/session/download_plan.rs)）。相邻窗口共享边界但不会合并，所以更细的拆分只需要 pack 写出更多窗口，客户端不用改。

DFS2 服务端无法把一个合并区间签成单个 URL 时，批量接口对该区间返回 `ERR_RANGE_NOT_SATISFIABLE`；这个拒绝重试也不会变，合并任务不再重试，直接由全部成员按 `Policy` 切片回退（见[下载规划器](./2026-09-21-download-planner.md)的重试与回退一节）。

### 拆包：`kachina-builder split`

`split` 把签名后的成品安装包拆成 `cas/{name}` 块与一份 `{ver}.json`（[`split_cli`](../../../builder/src/split.rs)）。块分三类：

- 头区 `[0, data_end)`，含全部 TLV 头；
- 每个 hint 窗口，带 TLV 头的连续字节；
- 窗口之外每个文件的 payload，不含 TLV 头。

`{ver}.json` 为 `{index, metadata, installer_end, size, extents}`，前三项与 DFS2 `data` 同构，后两项供静态模式映射。没有 hint 的多 extent 文档按 extent 边界派生合并窗口（[`derive_windows_from_extents`](../../../native/session/source.rs)）。

给定包内索引与 hint，extent 唯一确定：hint 与 extent 是同一份边界信息的两种写法，`split` 没有参数，同一个包在任何部署上切出的块名都相同。拆包前校验头区与 `metadata.installer` 一致，并拒绝截断的包、越界的窗口与越界的索引条目。

部署切片源就是把 `split` 的输出目录放上任意静态 HTTP 服务。新安装器指向 `{ver}.json`，旧安装器指向同一次构建的安装包，两者并行提供。

### 块命名：按存储字节寻址

块名是块字节的 XxHash3-128（32 位十六进制）。名字空间分两层：

- 包内条目名、`hashed/` 文件名与每份 `{ver}.json` 的 `index` 键是原始文件的 hash。这个名字空间属于单次构建：名字、字节与长度在同一次构建中一起产出、一起发布，同一原始内容在两个包里对应不同的压缩字节也互不影响。
- `cas/` 被所有构建共享，不同时间、不同压缩器的产物落进同一个目录。已发布的 `{ver}.json` 按精确长度引用块，所以名字必须由字节决定：任何同名块都可以安全覆盖，节点之间的副本也不会分叉。

内容相同而压缩字节不同的文件因此会存成不同的块，这份冗余由下一节的帧复用消除。

### 压缩帧复用：`gen -d` 接受安装包

`gen -d` 的值可以是旧版本的文件目录，也可以是旧版本的安装包，可以重复、可以混用（[`OldVersion`](../../../builder/src/old_version.rs)）。安装包同时提供两样东西：

- 补丁基准：旧 hash、文件清单与分类信息取自包内 metadata 的 `hashed`，只有 md5 的条目流式解码后计算 xxh；旧文件的原始字节由内嵌帧解码得到。更新器不在 `hashed` 里，它的旧字节是包头区 `[0, installer_end)` 经 [`normalize_installer_head`](../../../native/pack_format.rs) 抹掉布局头、PE `CheckSum` 与安全目录项之后的内容，经 `verify_installer_head` 校验通过后才采用。
- 可复用的压缩帧：压缩每个文件前，按文件 hash 依次在各个旧包里查同名条目。条目恰好是一个占满整个条目的 zstd 帧，且解码后大小与 xxh 都符合时，原样拷贝到输出目录，不再压缩；否则照常压缩。结束时打印复用与新压缩的文件数。

复用之后，内容不变的文件沿用旧版本的帧字节，`split` 切出的块名也不变，跨版本去重不依赖压缩器的版本、参数或线程数。换 zstd 或调整压缩参数只影响新增和变化的文件。复用没有命中时只多存一份，不影响正确性。

### 打包后签名与头区规范化

在线包与完整包均可做打包后 Authenticode 签名。`pack` 与 `replace-bin` 写出前通过 [`strip_pe_signature`](../../../native/pack_format.rs) 清理裸 base 自身的签名残留；`gen -u` 与目录模式 `OldVersion::Dir` 取更新器基准时通过 `canonicalize_updater_bytes` 截去在线包末尾补零与签名表并规范化头区（同时按原始与规范化哈希从 `metadata.hashed` 剔除位于源目录内的已签名更新器）；`split`、`old_version` 与客户端 `HashingWriter` 在校验或落盘 `updater.exe` / `uninstall.exe` 时一律执行 `normalize_installer_head`，使所有路径落盘的无签名 PE 与 `metadata.installer` 逐字节一致且不遗留悬空安全目录指针。`split` 与 `replace-bin` 读取输入包时按 `payload_end_offset` 忽略末尾签名表。

### 偏移宽度

包格式的 TLV 长度与索引偏移是 `u32`，属于已发布格式，不变。新加的字段一律使用 64 位：`{ver}.json` 的 extent、DFS2 `data` 的 `index` 与 `installer_end`、insight 的 `size` 与 `range`（[dfs.rs](../../../native/dfs.rs)）。JSON 数字没有宽度，线上格式不变。

## Alternatives considered

- 块按原始内容的 hash 命名：沿用没有命中而压缩器又变过时，同一个名字会对应不同的字节与长度。覆盖旧块会破坏引用它的旧清单，不覆盖则新清单的长度对不上；要避免，打包器写清单前就得看到共享存储里同名块的实际长度。
- 大文件按固定原始长度分段，每段是独立帧、按原始 hash 命名、整对象拉取：去重不依赖压缩器，但传输单位在构建时固定，失去服务端按请求调度的任意切片，而切片是走向单文件多连接下载的过渡；同时要改包格式、`split` 与规划器，并损失跨段的压缩率。
- `split` 读取上一版的 `{ver}.json` 来复用旧块：产物不再自包含，旧块被轮转清理后引用会悬空。
- 锁定 zstd 版本与压缩参数：项目以后无法升级 zstd。
- 构建时读取共享存储里的全部历史块：存储必须永久对每次构建可读，冷构建还要下载全部历史版本。
- 用 extent 边界取代 `data_split_hint`，由 `split` 按参数切分：两者一一对应，换掉 hint 要求 DFS2 把 `extents` 透传给客户端，`split` 也要带参数，同一个包在不同部署上会切出不同的块名。
- 寻址改用 SHA-256：威胁模型是意外损坏，不是恶意节点；节点能替换安装器本身时，换 hash 无济于事，防恶意节点需要包签名、元数据签名与中心服务端的证书固定，是另一套架构。
- `gen -d` 只接受目录、另加 `--reuse` 参数：补丁基准与复用来源是同一个旧版本，两个参数会让调用方传两遍，而且需要先把旧安装包解包到临时目录再传给 `-d`。

## Verification

| 判据 | 结果 |
|---|---|
| `#range=` 片段固定物理窗口，`#range=0-` 按整文件读取 | PASS：`url.rs` 的 `fragment_range_reads_the_pinned_window`、`dfs.rs` 的 `ranged_read_checks_status_and_length` |
| 合并组不跨窗口，跨边界的区间沿边界切开 | PASS：`download_plan.rs` 的 `windows_stop_merges_and_cut_singles`、`windows_normalization`、`cut_at_windows_drops_empty_ranges`；e2e `test:online-install-dfs2-split-hint` 核对没有请求跨越 hint 边界 |
| DFS2 拒签合并区间时直接回退 | PASS：`source.rs` 的 `unsatisfiable_range_surfaces_its_code`、`dfs.rs` 的 `range_not_satisfiable_is_recognized_in_the_chain` |
| extent 映射：空区间与溢出被拒，缺块不退回 hashed 地址，无 hint 时按 extent 派生窗口 | PASS：`extent_url_rejects_empty_and_overflowing_ranges`、`extent_doc_rejects_overflowing_end`、`extents_missing_file_does_not_fall_back_to_hashed_url`、`windows_fallback_derives_from_extents_and_keeps_hint` |
| `split` 拒绝截断、越界窗口、越界索引与头区不一致的包，空数据区不产 0 字节块 | PASS：`split.rs` 的 `truncated_pack_errors_instead_of_panicking`、`out_of_bounds_hint_window_errors_instead_of_panicking`、`index_entry_beyond_file_end_errors`、`installer_metadata_consistency_is_enforced_before_split`、`empty_data_region_yields_no_zero_length_cas_block` |
| 窗口上限按参数切段 | PASS：`pack.rs` 的 `split_hint_covers_only_mergeable_runs`、`split_hint_cuts_runs_at_the_segment_cap` |
| 静态 HTTP 拆包产物可直接安装 | PASS：e2e `test:online-install-extent`（请求了 `cas/` 下的文件，`split/` 下没有 `cas/` 与 `v2.json` 之外的请求） |
| 安装包作为旧版本：hash、清单与原始字节取自包内，更新器头区只在 xxh 相符时采用，非安装包文件报错 | PASS：`old_version.rs` 的 `hash_list_and_bytes_come_from_metadata`（含只有 md5 的条目）、`updater_head_cleared_and_accepted_when_xxh_matches`、`updater_absent_when_head_xxh_mismatches`、`non_package_file_is_a_hard_error`、`directory_old_version_reads_from_disk` |
| 复用原样拷贝旧帧；尾随字节、损坏、大小或 hash 不符的帧不复用 | PASS：`frame_reuse_copies_level1_frame_verbatim`（level 1 压缩的帧逐字节相同，证明没有重新压缩）、`frames_with_trailing_bytes_or_mismatch_are_rejected`、`corrupted_frame_is_rejected` |
| 安装包模式与目录模式产出相同的 metadata | PASS：e2e `test:prepare` 用 v1 安装包与 v1 目录分别生成 v2，`hashed`、`patches`、`deletes`、`packing_info` 相同，包括更新器补丁；安装包模式复用帧数大于 0 |
| 在线包与完整包打包后签名规范化、拆包、旧版本识别与换头剥离 | PASS：`pack_format.rs` 的 `clear_pe_signature_and_normalize_handle_pe32_pe32plus_and_large_lfanew`、`installer_image_end_strips_online_package_authenticode_tail`；`verified_write.rs` 的 `clear_head_strips_layout_and_pe_signature_to_canonical_unsigned_pe`；`gen.rs` 的 `canonicalize_updater_strips_signature_and_matches_unsigned`、`signed_updater_inside_input_dir_is_removed_from_metadata`；`old_version.rs` 的 `signed_offline_package_normalizes_updater_head`、`directory_old_version_normalizes_signed_updater`；`split.rs` 的 `signed_offline_package_splits_and_excludes_signature_tail`；`replace_bin.rs` 的 `replace_base_strips_trailing_authenticode_signature_from_signed_input` |
| 单测与 e2e | PASS：`cargo test --workspace --bins` builder 67、installer 279（1 ignored）、sfx 50；release e2e（`pnpm build`，x86_64-win7-windows-msvc，运行 e2e 的 shell 没有 `DEV` 环境变量，签名规范化改造前）`test:prepare`、`test:offline-update`、`test:online-update`（含更新器自更新到 v2）、`test:dfs2`（含 `online-install-dfs2-split-hint` 与 `online-install-extent`）、`test:builder-extract-replace` |
| 跨版本块复用率、换代时的存储增量 | 未测量 |

## Consequences

- 旧文件隔几个版本后原样回来，且期间压缩器变过时，传给 `-d` 的安装包里没有它的帧，该文件多存一份。传入更早的安装包可以覆盖这种情况，代价是 `gen` 也会针对它生成补丁。
- 复用对每个命中的文件做一次流式解码校验，直接借用 mmap 切片写盘，不把完整原文或压缩帧拷贝进堆内存；同时进行的文件数受 `-j` 约束。
- 更新器不作为独立条目存在包里，包内 metadata 也没有它的安装名：以安装包作为旧版本时，改名后的旧更新器不会进入删除项。
- pack 按"是否变化"给小文件分桶，变化的小文件聚在一起，更新时请求少；代价是每个版本的小文件窗口内容都不同，切出的窗口块跨版本不能复用，小文件为主的应用（例如 Electron 应用）每个版本都要重存全部小文件。改为稳定分组只涉及 pack 的排序与 `split`，不涉及客户端与协议。
- 窗口之外的大文件整个作为一个块，不受 `--max-window-mib` 约束；压缩后超过 CDN 单文件上限的文件放不上对应部署。需要时由 pack 写出切开它的窗口，`split` 需要同时支持窗口落在文件内部，客户端不用改。
- DFS2 只在包内 metadata 里看到 hint，切分策略的变化都要经过 pack 重新出包。
- 旧版客户端（0.5.1 及以前）写盘时只清零布局头而不清 PE `CheckSum` 与安全目录项，不兼容直接从已签名完整包拉取头区；新版本客户端之间对已签名完整包与已签名在线包全链路兼容。
