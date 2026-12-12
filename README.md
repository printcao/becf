# becf · b引擎

becf 是一个用 Rust 编写的 2D/3D 游戏引擎，内置 **Unity Editor 语义**的编辑器、自有脚本语言 **BECF**，并支持 Lua / Python 脚本。

## 能力

- **编辑器**：Scene 视图（自由飞行、框选、点选描边、Gizmo）、Hierarchy、Inspector、Console、工具栏、Play/Pause/Stop、Game 视图裁剪与视口投影。
- **组件化对象**：空对象、Transform、Mesh、Collider、Camera、Light、Script、UI、Audio、Terrain、Particle。空对象同样可以挂脚本；不挂 Collider 不会阻止运行，但会发生穿模。
- **3D 模型管线**：Blender → OBJ/MTL 导入，按 `usemtl` 拆多材质子网格，MTL `Kd` 着色；模型可参与编译打包。
- **BECF 语言**：数组、字典、字段、`for`、`break`、`continue`、字符串库、函数值、模块导入。
- **多语言脚本**：BECF（2D + 3D）、Lua 5.4（2D）、Python（2D）；统一黑板、事件与意图队列。
- **GPU 渲染**：默认 GL 后端，GPU 直显 3D 场景；`vk` 为实验后端，`rust` / `cpp` 为 CPU 诊断后端，可用 `BECF_RENDER_BACKEND` 覆盖。
- **无头模式**：不建窗口离屏抓帧；`--edit-script` 用 JSON 命令建实体、挂组件/脚本、设主相机并保存 `.bscene`。
- **项目与构建模板**：项目中心可新建项目，按 `project.json` / `build.json` 打包成可独立运行的目录；正式包默认 GPU/GL。

## 从源码构建

需要 Windows 10/11 x64、Rust（仓库已固定工具链版本）和 Visual Studio Build Tools 的 C++ 工作负载。

```powershell
git clone https://github.com/printcao/becf-engine.git
cd becf-engine
powershell -ExecutionPolicy Bypass -File tools\bootstrap.ps1
cargo run -p becf
```

完整依赖、链接器配置与常见问题见 [BUILDING.md](BUILDING.md)。仓库公开边界与提交规则见 [MAINTAINING.md](MAINTAINING.md)。

## 快速开始（发布包）

1. 解压发布包，双击 `becf.exe`。
2. 在项目中心点「新项目」，填写名称并选择模板。
3. 双击项目进入编辑器，开始搭场景、挂组件、写脚本。
4. 需要独立运行时，在项目中心选择项目并打包。

编辑器、项目结构和构建配置的完整说明见《编辑器使用教程》。

## 教程

| 文档 | 内容 |
|---|---|
| [01-BECF语言教程](manual/01-BECF语言教程.md) | BECF 语法、函数、模块、事件、场景接口 |
| [02-编辑器使用教程](manual/02-编辑器使用教程.md) | 项目中心、Scene 视图、选择/Gizmo、组件、Play、3D 模型与碰撞体、构建 |
| [03-Lua脚本教程](manual/03-Lua脚本教程.md) | Lua 5.4 事件约定、黑板/事件/意图、`.luabe` |
| [04-Python脚本教程](manual/04-Python脚本教程.md) | Python 静态检查、`.pybe`、当前能力边界 |
| [05-无头模式运行](manual/05-无头模式运行.md) | 离屏抓帧、`--edit-script`、`.bscene`、自动 Play |
