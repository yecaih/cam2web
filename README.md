# cam2web

一个 Linux V4L2 相机调试工具：在浏览器里看实时预览、读写相机控件。

## 运行

```sh
cargo run --release -- config/orin.toml
```

`config/orin.toml` 是 Jetson Orin 上的 Himax RGB / ToF 示例。已有可执行文件时，直接运行 `./cam2web config/orin.toml`。配置可只包含 `listen`，无需为通用相机添加 `[[devices]]`。

用示例配置启动后，打开 <http://localhost:8765/>（远程访问时把 `localhost` 换成板子的 IP），选中相机，点击「启动预览」。运行账号需要有 `/dev/video*` 的访问权限。服务无鉴权，请只在可信网络使用。

## 预览格式

- 匹配到 `[[devices]]` 的节点使用配置中的采集参数和 pipeline。
- 未匹配的单平面采集节点在启动时读取驱动当前的 FourCC、宽高和帧间隔（驱动支持时），不重新设置采集参数。通用 pipeline 将 `YUYV`、`GREY`、`RGB3` 按原尺寸编码为 JPEG；`MJPG` 直接输出相机提供的 JPEG 帧，不提供软件 JPEG 质量设置。
- 当前格式不受支持时，可以通过 `POST /api/start` 的 `format` 显式指定节点支持的格式和尺寸。需要 ToF 等专用处理时，添加对应的设备配置。同名节点导致配置匹配有歧义时，预览会报错，不会回退到通用 pipeline。

## 多窗口

每个浏览器标签页有独立的会话：可以在一个窗口打开 `/dev/video0`，另一个窗口打开 `/dev/video1`，两路预览同时运行。同一条采集节点同一时刻只允许一个窗口占用，后选的窗口会看到「其他窗口在用」并无法选择；关闭标签页后 15 秒释放（这段时间内刷新页面会保留选中状态和预览），异常断开后超过 120 秒没有心跳也会自动释放。

复制标签页会得到新的独立会话，不会和原窗口抢设备。实现细节见 [docs/architecture.md](docs/architecture.md)。

## 采集节点与控件节点

选中 `/dev/videoN` 后，cam2web 根据设备号从 `/dev/media*` 的 Media Controller 拓扑沿启用的链路向上找传感器。能唯一定位并打开 `/dev/v4l-subdevN` 时，两边共有的控件优先走传感器节点，周期读值也不再占用采集线程；采集和仅由视频节点暴露的控件仍走 `/dev/videoN`。找不到唯一的传感器节点或没有访问权限时，保留原来的视频节点路径。

不需要配置 subdev 编号。要启用这条路径，运行账号还需要能读取 `/dev/media*`，并读写对应的 `/dev/v4l-subdev*`；如果在程序外切换了媒体链路，请重新选择相机。

## 交叉编译

使用 musl 库，默认静态编译
```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release --target aarch64-unknown-linux-musl
```