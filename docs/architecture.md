# 架构

cam2web 的运行时按浏览器标签页隔离：每个标签页通过 `POST /api/session` 领到一个 View，独立选择 `/dev/videoN`、独立开流。同一条 V4L2 采集节点同一时刻只允许一个 View 占用。

## 组件

```mermaid
flowchart LR
    tab[浏览器标签页] -->|POST /api/session| http[HTTP 层]
    tab -->|"?view=N"| http
    tab -->|"/stream/N/{session_id}"| http
    http --> views[Views 注册表]
    views -->|N| camera[Camera 线程 N]
    camera -->|占用 / 释放| owners[NodeOwners]
    camera -->|帧| processor[processor 线程 N]
    processor -->|watch Output| http
    http -->|MJPEG| tab
```

- `Views`：保存 View 句柄，分配 id，回收过期 View。
- `Camera`：每个 View 一个线程，持有该 View 的设备、预览会话和控件状态。
- `NodeOwners`：`节点 -> View` 的占用表，保证一条采集节点只服务一个 View。
- `processor`：每个 View 一个线程，把最新帧编码后写入该 View 的 `watch` 通道。

## View 生命周期

```mermaid
stateDiagram-v2
    [*] --> Active: POST /api/session
    Active --> Active: 有效活动 / 刷新接管
    Active --> Grace: POST /api/release（带宽限期）
    Grace --> Active: 有效活动 / 刷新接管
    Grace --> Reclaimed: 宽限期结束
    Active --> Reclaimed: 120s 无活动且无流
    Active --> Released: POST /api/release（立即释放）
    Grace --> Released: POST /api/release（立即释放）
    Reclaimed --> [*]
    Released --> [*]
```

- 心跳间隔 10s；服务端每 5s 扫描一次，超过 120s 未活动的 View 连同设备一起释放。
- 页面关闭时用 `sendBeacon` 调 `/api/release` 并带 `grace_s: 15`。宽限期内有效活动会取消释放，否则由服务端回收。
- View id 和当前页面的 `instance` 存在 `sessionStorage`。浏览器报告为刷新（`navigation.type === "reload"`）时，新页面用旧实例标识接管原 View，保留选中状态和预览；其他导航创建新 View。
- 接管时，服务端核对旧实例并替换为新实例，同时取消待释放状态。接管无需等待旧页面的释放请求；旧实例随后到达的心跳或释放请求不会修改 View。

## 节点占用

```mermaid
sequenceDiagram
    participant A as 窗口 A
    participant B as 窗口 B
    participant O as NodeOwners
    A->>O: acquire(/dev/video0, A)
    O-->>A: true
    B->>O: acquire(/dev/video0, B)
    O-->>B: false
    B-->>B: 422 "已被其他窗口占用"
    A->>O: release(/dev/video0, A)
    B->>O: acquire(/dev/video0, B)
    O-->>B: true
```

`/api/nodes` 会给其他 View 占用中的节点打上 `in_use: true`，前端将其置灰。占用表变化时通过 `/api/nodes/events` 的 SSE 推给所有窗口，前端收到立即重取节点列表，不靠轮询等释放；10 秒的兜底轮询仍然保留。

## 请求路径

| 路径 | 说明 |
| --- | --- |
| `POST /api/session` | 创建 View，返回 `{"view_id": N}` |
| `POST /api/claim` | `{"view": N, "instance": "新实例", "previous_instance": "旧实例"}`，匹配旧实例时接管原 View；不匹配返回 403。旧客户端省略 `previous_instance` 时仍可接管处于释放宽限期的 View |
| `POST /api/heartbeat` | `{"view": N, "instance": "..."}`，保活；实例不符返回 403 |
| `POST /api/release` | `{"view": N, "grace_s": 15}`，宽限期内有活动则取消释放，`grace_s` 缺省为 0 |
| `GET /api/nodes/events` | 该 View 的 SSE，节点占用变化时推送 `nodes` 事件 |
| `GET/POST /api/*` | 其余接口都带 `?view=N`；View 不存在或已释放返回 410 |
| `GET /stream/{view}/{session_id}` | 该 View 的 MJPEG；session 不匹配返回 410 |

错误映射：`400` 请求体/参数错误，`403` View 属于其他页面实例，`410` View 过期，`409` 选择或预览已变化，`422` 设备占用或命令被拒，`503` 相机线程忙。
