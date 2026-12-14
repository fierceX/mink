# mink-config

Mink 的配置类型、分层解析和命名端点目录。需要 Rust 1.99+。

## 依赖方式

宿主需要读取 `.minkrc` 时，保留默认启用的 `config-file` 功能。

```toml
[dependencies]
mink-config = "0.1"
```

只使用配置基础类型时，关闭默认功能即可避免引入 TOML 解析。这也是 `mink-core` 默认运行时的用法。

```toml
[dependencies]
mink-config = { version = "0.1", default-features = false }
```

## 命名端点

在用户配置或显式配置中定义端点。项目配置不能声明命名端点或设置 `provider.default`。每个端点独立指定模型、地址和凭据，凭据来源可选 `api_key`、`api_key_env` 或 `auth = "none"`，三者互斥。

配置解析会拒绝未知字段和非法值。宿主决定配置来源的优先级，诊断不得包含密钥。详见[配置参考](https://github.com/fierceX/mink/blob/main/docs/reference/configuration.md)。
