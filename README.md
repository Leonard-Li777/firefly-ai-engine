<div align="center">

<img src="https://raw.githubusercontent.com/Leonard-Li777/firefly-ai-folder-desktop/master/assets/icon.webp" width="88" alt="Firefly AI Folder Logo" />

# Firefly AI Engine

### **萤核端侧 AI 推理宿主与显存自适应调度中心**
*Lightweight Standalone Local AI Inference Host & VRAM Scheduler*

<p>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square" alt="License" /></a>
  <a href="https://react.dev/"><img src="https://img.shields.io/badge/React-19.2-61dafb.svg?style=flat-square" alt="React 19" /></a>
  <a href="https://tauri.app/"><img src="https://img.shields.io/badge/Tauri-2.0-FFC131.svg?style=flat-square" alt="Tauri 2" /></a>
  <a href="https://github.com/ggerganov/llama.cpp"><img src="https://img.shields.io/badge/Engine-llama.cpp-orange.svg?style=flat-square" alt="llama.cpp" /></a>
  <a href="https://www.aifolder.net"><img src="https://img.shields.io/badge/Global-www.aifolder.net-6366f1?style=flat-square" alt="Global Website" /></a>
  <a href="https://aifolder.iocn.cn"><img src="https://img.shields.io/badge/官网-aifolder.iocn.cn-0ea5e9?style=flat-square" alt="国内官网" /></a>
  <a href="https://t.me/Firefly_AI_Folder_INTL"><img src="https://img.shields.io/badge/Telegram-Community-26A5E4?style=flat-square&logo=telegram" alt="Telegram" /></a>
</p>

<p>
  <a href="https://github.com/Leonard-Li777/firefly-ai-folder-desktop"><b>🖥️ Desktop Client</b></a> &nbsp;·&nbsp;
  <a href="https://github.com/Leonard-Li777/firefly-omni"><b>🦀 Omni Engine</b></a> &nbsp;·&nbsp;
  <a href="https://github.com/Leonard-Li777/ai-folder-organize"><b>🤖 Agent Skill</b></a> &nbsp;·&nbsp;
  <a href="https://apps.microsoft.com/detail/9PNFBHMK00BX"><b>🪟 Microsoft Store</b></a>
</p>

</div>

---

**Firefly AI Engine** 是专为 **[萤核智能文件夹 (Firefly AI Folder)](https://aifolder.iocn.cn)**（国际版：[www.aifolder.net](https://www.aifolder.net)）设计的独立外置、高可用端侧 AI 推理与模型管理平台（Tier 2 分级架构）。项目采用 **Tauri 2 (Rust Core) + React 19 + Tailwind CSS v4 + shadcn UI** 构建，旨在以超低资源占用（~15MB 独立应用包体、~25MB 闲置内存）提供生产级端侧大语言模型与多模态视觉模型的调度、推理与下载生命周期管理。

---

## 🌟 核心特性 (Key Features)

### 1. 🚀 1:1 对等移植的生产级推理调度矩阵
- **Max-Fill 显存自适应卸载**：
  - **Apple Silicon (Metal UMA)**：预留 3GB 系统运行开销，其余统一内存全部卸载，批大小设为 1024/512；
  - **集成显卡 / 核显 (iGPU)**：安全可用显存按 1.8~3.5GB 动态折算，按比例安全卸载 8~16 层，防止爆系统共享内存；
  - **独立显卡 (dGPU)**：预留 0.8GB 运行缓冲，可用显存容纳比 $\ge 88\%$ 时全量 GPU 加速 (`-ngl -1`)，装不下时精准压榨卸载层数；
- **核心防崩溃断言**：动态自适应微批计算，强制保证 `ubatch <= batch`，从根本上杜绝 `llama.cpp` 底层触发 `0xC0000005` 内存访问冲突；
- **Flash Attention 智能判定**：非 CPU + 非 Vulkan + 硬件计算能力支持（Turing 7.5+ 架构）时自动启用 `-fa auto`，其余场景安全回退；
- **CPU 留核调度**：永远保留至少 2 个物理核心给操作系统与前台 UI，`-t` 线程数自适应控制在 2~8 之间。

### 2. 🛡️ Windows 8.3 短路径安全防护
- 深度解决 C/C++ 底层程序处理包含中文、非 ASCII 字符或空格路径时的乱码截断与崩溃异常；
- 具备 `chcp 65001` 与系统活动代码页双向解码及 `fs.existsSync` 双重物理校验。

### 3. ⚡ DSpark 与 MTP 投机采样加速 (Speculative Sampling)
- 支持 DSpark 草稿模型配对（`--spec-type draft-dspark`，默认 `--spec-draft-n-max 6`——2026-10-20 实测调参甜点值：草稿命中率 4%~21%、平均仅接受 2.4~4.15 个词，旧值 15 时第 5 个起全部作废属无效计算；命中率高的低温场景可在参数抽屉调至 8），并显式指定 `--gpu-layers-draft -1` 确保草稿模型全量常驻显存，大幅提升小参数模型生成速率；
- 支持 MTP 预测草稿模型（`draft-mtp`，默认 `--spec-draft-n-max 6`）。

### 4. 🌐 双轨高速断点续传下载器与 10 语种模型元数据
- **网络探针与自动镜像**：300ms 快速探测网络，国内环境自动走 GitHub 代理与 ModelScope；海外环境直连 HuggingFace 与 GitHub 官方 Release；
- **内置 10 语种官方元数据包**：内嵌 `zh-CN`, `en-US`, `ja-JP`, `ko-KR`, `fr-FR`, `de-DE`, `es-ES`, `ru-RU`, `pt-PT`, `ar-EG` 的模型推荐与显存智能推导；
- **多模态投影器自动挂载**：针对多模态视觉模型，自动识别并关联下载 `--mmproj` 视觉投影器文件。

### 5. 🎛️ 多后端热切换与版本隔离升级生命周期
- **多后端硬件全矩阵支持**：支持 **CUDA 13.4 (最新驱动)**、**CUDA 12.4 (主流兼容)**、**Vulkan (GPU通用)**、**Intel SYCL**、**AMD ROCm**、**CPU (AVX2/AVX/NoAVX)** 及 **Metal (macOS)**；
- **运行态无缝热切换**：切换引擎即时持久化配置至磁盘，运行中自动平滑停止旧服务、重置降级标记并以新引擎拉起服务；
- **带版本号物理隔离部署**：引擎按独立版本目录解压（`llama-{version}-bin-...`），下载解压全流程旧服务零中断，彻底消除 Windows 文件锁占用冲突；
- **热升级与旧版本安全清理**：更新正在运行的引擎时解压校验通过后自动优雅热重启至最新构建版，旧进程释放后安全回收同后端历史旧版本目录与临时压缩包。

### 6. 🔒 进程生命周期严格单例与 Windows Job Object 守护
- **Windows Job Object 内核级级联销毁**：通过 Windows 作业对象（Job Object）并配置 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 限制，拉起 `llama-server.exe` 时自动挂载。当开发热更新重载、宿主进程重启或意外崩溃退出时，Windows 内核自动强杀所有子进程，从根本上解决孤儿死进程残留与显存泄漏问题；
- **启动前系统级孤儿清场（Purge Stale Processes）**：在拉起新进程前，利用 ToolHelp32 系统进程快照自动扫描并终结系统遗留的 `llama-server.exe` 僵尸进程，彻底杜绝端口顺延自增导致多实例并存的隐患；
- **操作互斥锁 (Operation Lock) 与 kill_on_drop 兜底**：核心协调器内置异步互斥锁，串行化处理“停止旧服务 → 等待退出 → 清场 → 启动新服务”，杜绝并发点击与模型切换竞态导致的重复拉起与句柄覆盖；同时在 `Command` 上启用 `kill_on_drop(true)` 防范异常泄漏。

---

## 🛠️ 技术栈 (Tech Stack)

- **主宿主**：Tauri 2 (Rust)
- **前端视图**：React 19.2 + TypeScript 5.9 + Tailwind CSS v4 + shadcn UI
- **构建工具**：Vite 6.4 + Vitest 3.2
- **状态管理**：Zustand 5
- **图标库**：Lucide React
- **推理后端**：llama.cpp (llama-server)

---

## 📦 目录结构 (Directory Layout)

```text
apps/firefly-ai-engine/
├── src/
│   ├── api/                     # 独立 API 客户端与高仿真 Mock 桥接
│   ├── assets/
│   │   └── models/              # 内嵌 10 语种官方推荐模型元数据
│   ├── components/
│   │   ├── common/              # 语言切换等公共组件
│   │   ├── engine/              # 计算引擎表格 (1:1 移植)
│   │   ├── hardware/            # 硬件检测与驱动降级诊断卡片
│   │   ├── model/               # 双轨模型库与断点下载
│   │   ├── monitor/             # 显存监控与推理参数微调
│   │   ├── storage/             # 模型存储目录自定义选择器
│   │   └── ui/                  # shadcn UI 基础原子组件
│   ├── hooks/                   # useModelDownload, useEngineDownload 等状态机 Hook
│   ├── lib/
│   │   ├── command-builder.ts   # 生产级 llama-server 动态命令行构建器
│   │   ├── i18n/                # 10 语种全局响应式多语言状态
│   │   ├── model-metadata-service.ts # 语言推荐模型与显存推导服务
│   │   ├── model-resolver.ts    # 1:1 对等移植模型物理路径解析器
│   │   ├── path-utils.ts        # Windows 8.3 短路径安全转换工具
│   │   ├── region-detector.ts   # 网络探针与镜像路由
│   │   └── unified-model-manager.ts # 统一模型管理器与投机配对
│   ├── stores/                  # 引擎全局状态管理
│   ├── App.tsx                  # 独立控制中心视窗
│   └── main.tsx
├── src-tauri/                   # Tauri 2 原生 Rust Core
└── tests/                       # 全量 Vitest 单元与组件测试套件
```

---

## 🚀 快速开始 (Getting Started)

### 安装依赖

```bash
pnpm install
```

### 启动开发环境

```bash
pnpm dev
```

### 运行自动化测试

```bash
pnpm test
```

### 生产环境构建

```bash
pnpm build
```

---

## 📄 开源许可证 (License)

本项目基于 [MIT License](LICENSE) 开源协议。
