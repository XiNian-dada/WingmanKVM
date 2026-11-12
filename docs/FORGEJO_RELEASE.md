# Forgejo 发布

主仓库是 <https://akyuu.leeinx.com/XiNian-dada/WingmanKVM>，本地 `origin` 使用它的 SSH 地址；`github` 保留旧上游。Forgejo 读取 `.forgejo/workflows/`，GitHub 继续读取 `.github/workflows/`。

源码下载可使用仓库 Actions 变量 `SOURCE_ARCHIVE_PROXY` 中的既有 SOCKS 代理地址；未设置时直连。它仅影响归档下载，不修改 Runner 主机网络，也不包含代理密码。

## 发布规则

- `.forgejo/workflows/release.yml` 在推送 `v*` 标签时发布。标签必须严格等于 `v` 加 `Cargo.toml` 的 `[package].version`；版本不一致会停止构建。
- `main` 上发布脚本/工作流的变更、相关 PR 和手动 `workflow_dispatch` 都只构建并保存 Actions 产物，不创建 Release。
- 内地 `mainland` Runner 使用 amd64 Debian bookworm 构建容器，Rust 1.93.1，先执行原生测试，再顺序交叉编译 ARM64 和 ARMv7。校验 ELF 架构和最高 glibc 符号版本不超过 2.36。每次最多两个 Cargo 构建任务；不要求 ARM64 Runner。
- 进程组测试通过 `tini -s` 回收孤儿子进程，避免容器的 `tail` PID 1 保留僵尸进程；测试仍检查整个进程组退出，不跳过用例。
- 两个架构都成功后才打包并发布。`vX.Y.Z-rc.N` 等带后缀版本标记为预发布；`vX.Y.Z` 标记为正式版。
- 使用 Forgejo 为作业提供的临时 Token，不需要额外 PAT Secret。先建 draft、上传并核验所有附件名称和大小，最后公开 draft。中断时保留 draft；已有正式 Release 或带附件的 draft 会拒绝覆盖，需先人工检查。工作流不会删除已有 Release 或附件。

每个 Release 包含：

```text
wingmankvm-v<VERSION>-aarch64-unknown-linux-gnu.tar.gz
wingmankvm-v<VERSION>-armv7-unknown-linux-gnueabihf.tar.gz
wingmankvm-v<VERSION>-source.tar.gz
SHA256SUMS
BUILD_INFO.json
get.sh
```

两个安装包包含 `wingmankvm`、`deploy/install.sh`、部署辅助文件和编解码器许可证。CI 用 Forgejo archive API 下载完整提交，源码包复用同一份归档，包含固定版本的编解码器源码和补丁；不包含工作区状态和构建缓存。`BUILD_INFO.json` 记录仓库、提交号、版本和工作流路径；这是普通构建记录，不是签名证明。GitHub 的 `gh attestation verify` 不适用于 Forgejo 发布包。

## 运行方式

先只构建验证，使用 `fgj`：

```bash
fgj actions workflow run release.yml --ref main -R akyuu.leeinx.com/XiNian-dada/WingmanKVM
```

发布时先核对版本、提交、检查结果和远端已有标签，再明确推送一个标签。例如当前版本为 `2.0.0-rc.1` 时：

```bash
git tag v2.0.0-rc.1 <经过验证的提交SHA>
git push origin refs/tags/v2.0.0-rc.1:refs/tags/v2.0.0-rc.1
```

不要用 `--tags` 批量上传。本次添加规则不会自动创建版本标签或发布版本。

## 私有仓库的下载与升级

该仓库目前是私有仓库，Release 附件也需要认证。请登录 Forgejo 下载对应安装包和 `SHA256SUMS`，复制到 KVM 主机的同一目录，执行 `sha256sum -c SHA256SUMS --ignore-missing`，检查归档中的 `deploy/install.sh` 后安装。

`scripts/get.sh` 已支持 `WINGMANKVM_API_URL` 和 `WINGMANKVM_DOWNLOAD_BASE`，可以选择其他公开发布源，但当前没有私有 Forgejo 认证入口。网页在线升级和系统升级辅助程序仍固定使用 GitHub；仅添加 Forgejo 发布规则不会让它们改用私有发布源，也不在设备上部署任何修改。

`.forgejo/workflows/regression.yml` 保留已有供应链、Rust、前端、安装、HTTP/UI 和权限测试。权限测试在独立的一次性容器内运行，不改 Runner 主机权限。
