# toycode

Pi-style 的 Rust coding agent，支持交互式 TUI 与非交互文本 / JSON 输出。

- 无参数运行进入交互式 TUI
- `--mode text/json` 用于非交互输出
- `--provider` 选择配置中的模型，`-c/--continue` 续接最近会话

## 构建

```bash
cargo build --release
```

## 运行

```bash
cargo run -- "问题"
```

## 许可证

MIT —— 见 [LICENSE](LICENSE)。
