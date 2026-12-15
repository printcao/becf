# BECF 语言教程

BECF 是 becf 引擎自带的脚本语言，用于编写游戏逻辑、场景交互和 3D 节点构建。它是**事件驱动**的：引擎在特定时机调用脚本里的 `on 事件名(...)`，脚本再通过引擎函数操作场景、黑板、UI 和音频。

脚本文件扩展名为 `.becf`，在编辑器中通过实体的 **Script** 组件绑定。一个实体可以绑定多个脚本，每个脚本可以监听一个或多个事件。

## 1. 第一个脚本

```becf
on start() {
    print("hello, becf");
}

on tick(dt) {
    // dt 是距上一帧的秒数
}
```

绑定方式：

1. 在 Hierarchy 选中实体；
2. Inspector →「+ 添加组件」→ Script；
3. 脚本路径填 `scripts/hello.becf`，事件填 `tick`。

`on start` 在场景开始运行前调用一次；`on tick` 每帧调用。事件名不存在时不会报错，只是不会被调用。

## 2. 词法与字面量

### 2.1 注释

```becf
// 单行注释

/*
   多行注释
   不支持嵌套
*/
```

### 2.2 数字

BECF 只有一种数值类型：双精度浮点数（f64）。没有整数与浮点之分。

```becf
12
3.14
.5
1e3
2.5E-2
0x76513a      // 十六进制，常用于颜色
0x1F
```

十六进制大小写 `x` 均可；数字下划线可读性分隔，例如 `1_000_000`。

### 2.3 字符串

双引号或单引号都可以，支持转义：

```becf
"hello"
'hello'
"第一行\n第二行"
"路径：C:\\temp"
"引号：\""
```

字符串按 **Unicode 字符**索引，不是字节偏移；中文可以直接写。

### 2.4 布尔与空值

```becf
true
false
nil
```

空值关键字是 `nil`，不是 `null` 或 `None`。

真值规则：只有 `false`、`nil`、数字 `0`、空字符串 `""` 为假；空数组 `[]`、空字典 `{}`、非零数字、非空字符串都为真。

### 2.5 数组与字典

```becf
var a = [1, 2, 3];
var b = [1, "two", true, nil];   // 元素可以混类型，允许尾逗号
var d = {"hp": 10, "name": "hero"};
var e = {hp: 10, name: "hero"};  // 裸键等价于字符串键
```

规则：

- 字典键只能是字符串；裸键会自动转成字符串。
- 数组是一维的；多维用嵌套数组。
- 数组和字典是**引用语义**：`var b = a; push(a, 1);` 之后 `b` 也能看到新元素。

### 2.6 标识符

字母或下划线开头，后面可跟字母、数字、下划线；允许中文字符。

关键字：

```text
var  let  fn  return  if  else  while  for  in  break  continue
true false nil and or not import export from as
```

BECF 没有 `class`、`new`、`try` / `catch`、`async` / `await`。

## 3. 语句与表达式

### 3.1 语句与块

普通语句以 `;` 结尾；`{ }` 块结束后不要求分号。空语句（单独一个 `;`）合法。

块只是语句列表，不产生新的作用域。

### 3.2 赋值

只有 `=` 赋值，支持变量、数组下标和字典字段：

```becf
x = 1;
a[0] = 2;
d.hp = 20;
d["hp"] = 30;
```

没有 `+=`、`-=`、`*=`、`++`、`--`。需要自增时写：

```becf
x = x + 1;
```

### 3.3 if / else if / else

```becf
if (hp <= 0) {
    die();
} else if (hp < 30) {
    warn();
} else {
    heal();
}
```

条件必须带括号。

### 3.4 while

```becf
while (i < 10) {
    i = i + 1;
}
```

### 3.5 for

C 风格 for 必须带括号，三段用分号分隔：

```becf
for (var i = 0; i < 6; i = i + 1) {
    node_box "wall", 0, 0, 0, 1, 1, 1, 0x888888;
}
```

for-in 遍历数组或字符串，括号可省略：

```becf
for side in [-1, 1] {
    // side 依次为 -1、1
}
```

遍历字典要先取键：

```becf
for k in keys(d) {
    print(k, d[k]);
}
```

`break` 立即跳出循环；`continue` 跳过本次循环剩余语句。C 风格 for 里的 `continue` 会先执行 step，再回到条件。

### 3.6 运算符

从低到高：

1. `or` / `||`
2. `and` / `&&`
3. `==` `!=` `<` `>` `<=` `>=`
4. `+` `-`
5. `*` `/` `%`
6. 一元 `-`、`!`、`not`
7. 调用 `f()`、下标 `a[i]`、字段 `d.k`

补充语义：

- `&&` 与 `and`、`||` 与 `or`、`!` 与 `not` 是同一套运算符的两种写法。
- `&&` / `||` 会短路，并返回操作数本身（与 JavaScript 一致）：`a && b` 在 `a` 为假时直接返回 `a`，不求值 `b`；`a || b` 在 `a` 为真时直接返回 `a`。
- `+` 只要有一侧是字符串就做拼接，否则做数值加法。
- `/` 和 `%` 除零不报错，结果为 `0`。
- `==` 对数组、字典做深度比较；`nil` 只等于 `nil`。需要判断两个引用是否同一对象时用 `same(a, b)`。

## 4. 变量与作用域

### 4.1 var 与 let

`var` 和 `let` 完全等价：

```becf
var x = 1;
let y = 2;
```

函数或事件内声明的变量是**函数级局部变量**，没有块级作用域。编译器会先收集函数内所有声明并分配槽位，因此同名变量在块内重复声明会复用同一个槽。

顶层（函数和事件之外）的 `var` 是全局变量，在脚本初始化时执行。

### 4.2 隐式全局

函数内给一个既不是局部变量、也不是参数的名字赋值，会写入全局槽：

```becf
fn set_score(v) {
    score = v;      // 隐式全局
}
```

读取未声明的名字返回 `nil`。新代码建议所有变量都显式 `var`，避免隐式全局污染。

### 4.3 跨事件状态

引擎每次触发事件都会重新初始化脚本，并重新执行顶层初始化。因此：

```becf
var score = 0;      // 每次事件都会重新变成 0

on tick(dt) {
    score = score + 1;   // 不要依赖它跨帧保留
}
```

跨事件状态请使用黑板或标记：

```becf
on start() {
    bb_set_world("score", 0);
}

on tick(dt) {
    var score = bb_get_world("score");
    score = score + 1;
    bb_set_world("score", score);
}
```

常用持久化接口：

| 接口 | 用途 |
|---|---|
| `flag_set(key, value)` / `flag_get(key)` | 数值型标记，可随存档保存 |
| `bb_set_world(key, value)` / `bb_get_world(key)` | 世界黑板，跨场景/跨脚本共享 |
| `bb_set_ui(key, value)` / `bb_get_ui(key)` | UI 黑板 |

## 5. 函数

### 5.1 定义与调用

```becf
fn add(a, b) {
    return a + b;
}

var r = add(2, 3);   // 5
```

- 参数没有类型标注，也没有默认值语法；缺省参数用 `nil` 判断。
- 实参少于形参时，缺失参数为 `nil`；多出的实参被忽略。
- 没有 `return` 或 `return;` 时返回 `nil`。
- 函数在编译前预登记，支持递归和互相递归。
- 调用栈深度上限 64 层；每个顶层事件/初始化调用有 400,000 条指令预算，死循环会被中断。

### 5.2 一等函数

函数可以当值传递、存进字典、再取出来调用：

```becf
fn twice(x) {
    return x * 2;
}

var f = twice;
print(f(3));          // 6

var table = {"fn": twice};
print(table["fn"](4)); // 8
```

当前不支持闭包捕获：函数值不携带定义时的局部环境。回调里需要的数据请显式传参，或写到模块级状态/黑板。

没有类、`this`、原型、继承、异常和协程。`obj.method()` 的语义是「取字段里的函数值再调用」，不会自动注入 `obj`。

## 6. 内置函数

这些函数由引擎直接提供，不需要额外绑定：

| 函数 | 说明 |
|---|---|
| `len(x)` | 数组、字典或字符串长度 |
| `push(arr, v)` | 末尾追加，返回新长度 |
| `pop(arr)` | 弹出末尾元素并返回 |
| `has(d, k)` | 字典是否包含键 |
| `keys(d)` | 返回字典键数组 |
| `same(a, b)` | 引用同一性；数组/字典/函数按地址，标量按值 |
| `splice(arr, start, deleteCount, ...items)` | 原地删除/插入，返回被删元素数组；负 `start` 从末尾算 |
| `random()` | 返回 `[0, 1)` 的随机数 |
| `upper(s)` / `lower(s)` | 大小写转换 |
| `trim(s)` | 去掉首尾空白 |
| `substr(s, start, len)` | 子串，`start` 是字符下标 |
| `find(s, sub)` | 查找子串，找不到返回 `-1` |
| `split(s, sep)` | 切分为数组 |
| `format(tpl, ...)` | `{}` 顺序占位、`{0}` 位置占位、`{{` / `}}` 转义 |
| `num(v)` | 转数字，失败返回 `0` |
| `str(v)` | 转字符串 |
| `sin` `cos` `tan` `asin` `acos` `atan` | 三角函数 |
| `atan2(y, x)` | 注意第一个参数是 y |
| `hypot(...)` | 平方和开方 |
| `abs` `floor` `ceil` `round` `sqrt` `min` `max` `pow` | 数学函数 |
| `print(...)` / `log(...)` | 输出到引擎日志 |

注意：

- `round` 采用「半值远离 0」的规则；需要 JavaScript 的 `Math.round` 语义时写 `floor(x + 0.5)`。
- `min` / `max` 支持变参。
- `push` / `pop` / `has` / `keys` / `splice` 是全局函数，不是数组方法；BECF 没有 `arr.push(...)` 这种写法。

## 7. 模块与导入

BECF 支持库级模块。库名使用 `dr.` 前缀，导入在编译期展开。

### 7.1 三种写法

```becf
// 选择性导入
from dr.terrain import height_at, base_height_at
from dr.rooms import chair as seat

// 整库引入
import "dr.terrain"

// 命名空间别名
import dr.weather as W
var h = W.height_at(3, 4);
```

### 7.2 导出

库文件里在声明前加 `export`：

```becf
export fn height_at(x, z) {
    return 0;
}

export let base_height = 1.5;
```

### 7.3 规则与限制

- 导入在编译期解析并合并；运行期不再查找库文件。
- 库不存在、符号未导出、循环依赖都是编译期错误，并带 `文件:行号`。
- 没有默认导出；需要别名时用 `import dr.x as 名字`。
- 跨库只共享函数和 `export let` 全局槽，没有对象级命名空间实例。

### 7.4 不用 import 的多文件组织

多个独立 `.becf` 文件可以通过场景或 Script 组件分别绑定。不同脚本文件之间不能直接调用对方的 `fn`；需要协作时使用黑板、标记或 `emit` 事件。

脚本查找顺序（相对路径优先相对场景文件）：

1. 场景文件所在目录；
2. 场景目录的上一级；
3. 当前工作目录；
4. 当前工作目录下的 `dist`。

在编辑器中运行时可以直接读取 `.becf` 源文件；发布包只加载编译后的脚本容器。

## 8. 事件

### 8.1 声明

```becf
on start() {
    world_clear();
    world_bounds(-12, -12, 12, 12);
}

on key(code) {
    if (code == "W") {
        // 前进
    }
}

on interact(id) {
    // 玩家按交互键并命中节点，id 是节点名
}

on tick(dt) {
    // 每帧
}
```

### 8.2 引擎当前调用的事件

| 事件 | 参数 | 触发时机 |
|---|---|---|
| `start` | 无 | 场景加载后、世界几何构建前 |
| `key` | `code`（按键名） | 每帧检测到按键 |
| `interact` | `id`（交互节点 id） | 玩家按交互键且命中节点 |
| `execute` | 无 | 每帧输入之后、AI 之前 |
| `decide` | 无 | 每帧 AI 决策阶段 |
| `tick` | `dt`（秒） | 每帧世界同步之后 |

每帧顺序：输入/按键/交互 → `execute` → `decide` → `tick` → 帧末派发 `emit`。

### 8.3 发送事件

```becf
emit("door_opened", {"id": "door_1"});
```

事件会延迟到当前脚本调用结束、帧末统一派发，避免脚本重入。

## 9. 场景、节点与材质

以下都是脚本可调用的引擎函数，不是语言语法。

### 9.1 世界与材质

```becf
world_clear();
world_bounds(-12, -12, 12, 12);
mat_define("desk_wood", 0x76513a, "wood", 1.0);
```

`mat_define(name, color, surface, detail)`：

- `color` 可以是数字颜色、已注册材质名，或材质字典；
- `surface` 可用值：`none` `paint` `wood` `plaster` `stone` `rock` `thatch` `tile` `cloth` `paper` `metal` `earth` `bark`；
- 材质字典支持 `color` `surface` `scale` `amp` `bump` `fine` `detail` `emissive` `strength`。

### 9.2 节点原语

所有建节点函数的第一个参数都是父节点 id，`0` 表示根节点；位置是父空间局部坐标；`opts` 是可选字典。

| 函数 | 参数 |
|---|---|
| `node_group(parent, x, y, z, ry, opts)` | 位置与绕 Y 旋转 |
| `node_box(parent, x, y, z, w, h, d, mat, opts)` | `w/h/d` 是完整尺寸 |
| `node_cyl(parent, x, y, z, r_top, r_bot, h, seg, mat, opts)` | 顶/底半径、高、径向段数 |
| `node_sphere(parent, x, y, z, r, w_seg, h_seg, mat, opts)` | 半径、经纬段数 |
| `node_cone(parent, x, y, z, r, h, seg, mat, opts)` | 半径、高、段数 |
| `node_torus(parent, x, y, z, R, tube, r_seg, t_seg, mat, opts)` | 主半径、管半径、两段数 |
| `node_beam(parent, x0, y0, z0, x1, y1, z1, w, h, mat, opts)` | 两端点与截面宽高 |
| `node_curtain(parent, x, y, z, w, h, kind, angle, main, alt, tie)` | 窗帘组合：`kind` 为 `"sheer"` 或 `"heavy"` |

`opts` 支持的键只有：

- `rx` / `ry` / `rz`：欧拉角，弧度，XYZ 顺序；
- `s`：统一缩放；
- `sx` / `sy` / `sz`：分轴缩放；
- `collider`：布尔，生成 XZ 碰撞 AABB；
- `emissive`、`strength`：自发光相关。

示例：

```becf
var mat_wall = mat_define("wall", 0xcccccc, "plaster", 1.0);
node_box(0, 0, 1.5, -4, 8, 3, 0.2, mat_wall, {"collider": true});
```

也可以使用无括号调用形式：

```becf
node_box "wall", 0, 1.5, -4, 8, 3, 0.2, mat_wall, {collider: true};
```

### 9.3 相机、查询与交互

| 函数 | 说明 |
|---|---|
| `camera_set(x, y, z, tx, ty, tz, fov)` | 设置相机位置、注视点和视野角 |
| `nearest_interact_id(x, z, r)` | 找最近的交互节点 |
| `node_distance(id, x, z)` | 节点到点的距离 |
| `node_label(id)` | 节点显示名 |
| `node_dialogue_id(id)` | 节点对话 id |
| `dialogue_open(id)` / `dialogue_close()` / `dialogue_set_text(...)` | 对话控制 |
| `set_prompt(text)` | 屏幕底部交互提示 |
| `sfx_play(name)` | 播放音效 |
| `input_axis()` | 读取输入轴 |
| `world_to_screen(x, y, z)` | 世界坐标转屏幕坐标 |

### 9.4 当前没有的 3D 能力

- 没有弧形/部分圆柱、旋转体、拉伸体；`node_cyl` 只能生成完整圆柱。
- `opts` 里的 `bevel` 会被静默忽略。
- 材质字典没有 `rim`、`sss`、`grain`、`hair` 等通道。
- 脚本侧没有 billboard、additive 混合、帧动画采样接口。

## 10. 组件、物理与音频

这一节讲**运行期给实体加组件**。BECF 没有对象语法，组件 API 一律是宿主函数，签名里带实例下标 `index`。

### 10.1 拿自己的实体句柄

```becf
on start() {
    var me = entity_id();   // 当前 Script 组件所在实体的 EntityId
}
```

同一个实体可以挂多个 Script，每个脚本拿到的 `entity_id()` 都是它所在的实体。

### 10.2 四个组件函数

| 函数 | 返回值 | 说明 |
|---|---|---|
| `add_component(e, kind)` | 实例下标，失败 `-1` | 加组件；唯一组件重复加**返回已有下标**，不会产生第二个 |
| `get_component(e, kind, index, field)` | 字段值 | 读一个字段；`index` 是该 kind 的实例序号 |
| `set_component(e, kind, index, field, value)` | `1` 成功 / `0` 失败 | 写一个字段；字段名或类型不对返回 0，不静默改 |
| `remove_component(e, kind, index)` | `1` / `0` | 移除指定实例；删除后同实体后续实例下标前移 |

`kind` 在**脚本 API** 里只认引擎名（大小写不敏感，另有 `rigid_body`、`碰撞体` 等中文/下划线别名）：

| Unity 名 | 脚本里请写 | 说明 |
|---|---|---|
| `AudioSource` | `Audio` | 音源，可多实例 |
| `BoxCollider` / `SphereCollider` / `CapsuleCollider` | `Collider` | 用 `shape` 区分 0=box / 1=sphere / 2=capsule |
| `MeshRenderer` / `MeshFilter` | `Mesh` | 渲染网格 |
| `AudioListener` | `AudioListener`（或 `listener` / `监听器`） | 每实体唯一 |

> **重要（2026-12-13 四语言实测）**：`add_component(me, "BoxCollider")`、`add_component(me, "AudioSource")` 在**脚本里**仍报“未知组件”——Unity 别名目前只在无头命令 op 层（`{ "op": "add_component", "kind": "BoxCollider" }`）可用，脚本宿主还没接（GAP-1）。所以脚本示例统一写引擎名。

未知类型**安全失败**：记一条 `add_component 未知组件 "X"`，返回 `-1`，不会崩、不会加半个组件。BECF 拿 `-1`，Lua/Python 抛可捕获错误。

按当前代码（`component.rs:175-187`）的唯一性：`Transform / Mesh / Ui / Terrain / Rigidbody / AudioListener` 为每实体唯一；`Camera / Light / Script / Collider / Audio / Particle / VolumeCloud` 可多实例。主相机的“全场景唯一”由 `set_main_camera` 保证，与组件唯一性是两件事。

### 10.3 Rigidbody 与 Physics.gravity

Rigidbody 字段（schema 名，写 `useGravity` 这类 Unity 名也会归一）：

| 字段 | 类型 | 说明 |
|---|---|---|
| `gravity` | bool | 对应 Unity `useGravity` |
| `mass` | number | 质量 |
| `velocity` | [x,y,z] | 速度，用下面的函数读写 |
| `kinematic` | bool | 对应 Unity `isKinematic` |

物理专用函数：

| 函数 | 说明 |
|---|---|
| `set_gravity(x, y, z)` / `get_gravity()` | 世界重力（Unity `Physics.gravity`），默认 `(0,-9.81,0)` |
| `rigidbody_velocity(e)` | 读速度 `[x,y,z]` |
| `set_rigidbody_velocity(e, x, y, z)` | 写速度 |
| `is_grounded(e)` | 是否接地 |
| `try_jump(e, speed)` | 接地才起跳；空中返回失败（不静默二段跳） |
| `add_force(e, x, y, z)` / `add_impulse(e, x, y, z)` | 持续力 / 瞬时冲量 |

完整示例（`scripts/jump.becf`，与 Lua / Python 版同语义）：

```becf
var JUMP_V = 7.4;
var GRAVITY = -18.0;
var RB = 0;
var BOX = 0;
var BOX_SIZE = [0.8, 1.8, 0.8];

on start() {
    var me = entity_id();

    RB = add_component(me, "Rigidbody");
    set_component(me, "Rigidbody", RB, "useGravity", true);
    set_component(me, "Rigidbody", RB, "mass", 1.0);

    BOX = add_component(me, "Collider");
    set_component(me, "Collider", BOX, "shape", 0);      // 0 = box
    set_component(me, "Collider", BOX, "size", BOX_SIZE);

    set_gravity(0, GRAVITY, 0);
    log("[becf] gravity = " + get_gravity());
}

on key(code) {
    if (code == "Space" or code == "W" or code == "ArrowUp") {
        var me = entity_id();
        if (is_grounded(me)) {
            if (try_jump(me, JUMP_V)) {
                log("[becf] jumped, v = " + rigidbody_velocity(me));
            }
        }
    }
}
```

> 注意 `shape` 用的是数字枚举 `0 = box`。**脚本里没有 `BoxCollider` 这个别名**（2026-12-13 实测报“未知组件”），必须写 `Collider` + `shape`；`BoxCollider` 只在无头 op 层可用。

### 10.4 AudioSource 与 AudioListener

AudioSource 字段（Unity 名，脚本层自动归一）：

| 字段 | 说明 |
|---|---|
| `clip` | 音频文件，项目相对路径（如 `audio/bgm_home.ogg`） |
| `volume` | 音量，默认 1.0 |
| `pitch` | 音高，默认 1.0 |
| `loop` / `looping` | 循环 |
| `mute` | 静音 |
| `play_on_awake` | 进场自动播放 |
| `spatial_blend` | 0 = 2D，1 = 3D |
| `min_distance` / `max_distance` | 3D 衰减范围 |

播放控制：

| 函数 | 说明 |
|---|---|
| `audio_play(e)` | 播放该实体第 0 个 AudioSource；`clip` 空/文件不存在/解码失败返回 0 并带原因 |
| `audio_stop(e)` / `audio_pause(e)` / `audio_resume(e)` | 停 / 暂停 / 继续；只清运行态，不改场景数据 |
| `audio_play_one_shot(e, clip, volume)` | 一次性音效，不占 AudioSource 播放槽 |
| `audio_state(e)` | 返回播放状态（是否在播、时间、clip） |
| `audio_listener_volume()` / `set_audio_listener_volume(v)` | 全局监听器音量 0..1 |
| `audio_stats()` | 播放统计（plays/stops/one_shots/voices/dropped） |

```becf
var CLIP_BGM = "audio/bgm_home.ogg";
var CLIP_HIT = "audio/sfx/hit.ogg";

on start() {
    var me = entity_id();
    var a = add_component(me, "Audio");
    set_component(me, "Audio", a, "clip", CLIP_BGM);
    set_component(me, "Audio", a, "volume", 0.8);
    set_component(me, "Audio", a, "loop", true);

    set_audio_listener_volume(0.7);
    log("[becf] play = " + audio_play(me));
    log("[becf] one_shot = " + audio_play_one_shot(me, CLIP_HIT, 0.9));
}
```

支持的编码：Ogg/Opus（已验证）、WAV PCM 8/16 bit（已验证）、WAV float32（代码路径）。WAV 24/32 bit 与 `WAVE_FORMAT_EXTENSIBLE` 返回明确错误，不当静音（GAP）。

无输出设备时 Play 打印 `[audio] 无输出设备：<原因>（Play 内不出声；离线混音/导出 WAV 仍可用）`，离线混音不受影响。

### 10.5 运行期组件会不会写回 `.bscene`

- 设计语义：脚本 `add_component` 产生的实例标 `runtime`；`save_scene()` 默认 `include_runtime:false`，**不写回**；`Stop` 走 Play 前快照回滚。
- 当前实现（2026-12-13）：`EntityHost::add_component` 直接调 `component::add_default`，**没有**记进 `RuntimeApi.created`；因此 Play 期间手动保存场景仍可能把运行期组件写进 `.bscene`。这是**部分 GAP**，以“初场景干净、Stop 回滚”为准，不要依赖运行期组件被自动持久化。
- 需要留档时用 `save_runtime_scene()` / 无头的 `save_runtime`，而不是普通保存。

### 10.6 已验证 / 未验证 / GAP（BECF 视角）

**已验证**

- BECF 组件契约（`g_script_components_becf`，5 项）与音频契约（`g_script_components_audio`，5 项）。
- BECF 无头 Play 真机：`Rigidbody`、`Collider` 进入 `EntityWorld`，未知组件返回 `-1`（日志 `[becf] add_component(Rigidbody) -> 0`）。
- 引擎侧 `RuntimeApi`（7 项）与物理运行时（9 项）单测：唯一组件去重、字段读写、重力、速度、跳跃、二段跳拒绝。
- 音频离线混音与 WAV 导出（10 条音频单测）。

**未验证 / GAP**

- **四语言联跑（`four_lang_v3.json`，2026-12-13）：`exit 0` 但 `started=2 failed=2`**——BECF 报 `BoxCollider` 未知、Lua 的 `set_component` 失败、Python 仍 Stub、C# 全部 `E_UNKNOWN_FN`。所以“四语言组件都通”不成立；BECF 侧能确定可用的是 `Rigidbody` + `Collider` 引擎名。
- 运行期加的 Rigidbody/Collider 参与真实物理步进与**画面位移**：无头 Play 60 帧后 `pos` 仍是 `(0,3,0)`，未下落（GAP-2）。
- 脚本侧 `add_component` 绕过 `RuntimeApi`，保存泄漏（见 10.5）。
- C# / Python 端到端的组件与音频宿主调用未接线（`E_UNKNOWN_FN`）。
- 3D 位置衰减、多普勒、AudioMixer 声道组未做。
- 运行期新增 Script 组件不会获得当前 Play 的 `on_start`。

## 11. 与 Lua / Python 的分工

- **BECF**：3D 场景节点、游戏逻辑、交互、组件、物理、UI 黑板。
- **Lua 5.4**：2D UI/HUD、配置、组件与物理/音频调用；通过黑板和事件与 BECF 通信。3D 几何创建（`node_box` 等）仍属 BECF。
- **Python**：由 pyflow 后端执行（内嵌 CPython 3.11.9，正式包固定带 `pyflow.dll`）；事件与组件 API 与 Lua 同名，打包为 `.pybe`。编辑器/无头 Play 的 `.py` 派发仍按待验证项处理。

跨语言只传 `number`、`string`、`boolean`、数组、字典；实体用 `Entity` 引用传递（Lua/Python 通过 `Entity.self()` 拿当前实体）。

## 12. 常见错误

**顶层变量不跨帧**

每次事件都会重新初始化脚本并重跑顶层初始化。跨事件状态用 `bb_set_world` / `bb_get_world` 或 `flag_set` / `flag_get`。

**`for k in d` 取不到字典值**

for-in 只按整数下标遍历数组和字符串。字典要先 `keys(d)`。

**`x == nil` 把 0 或 false 当成缺省**

`nil` 只等于 `nil`；`0 == false` 为真，但 `0 == nil`、`false == nil` 都为假。需要严格判断时用 `same`。

**写了 `x++` 或 `x += 1`**

BECF 不支持自增和复合赋值，写成 `x = x + 1`。

**函数里用了外层局部变量做回调**

BECF 不支持闭包捕获。把需要的值作为参数传进去，或写到黑板。

**除零得到 0 而不是无穷大**

BECF 的 `/` 和 `%` 除零一律返回 `0`，与 JavaScript 的 `Infinity` / `NaN` 不同。

## 13. 完整示例：移动与计分

```becf
// scripts/player.becf

on start() {
    bb_set_world("score", 0);
    bb_set_world("pos_x", 0);
    bb_set_world("pos_z", 0);
    set_prompt("WASD 移动，收集金币");
}

on key(code) {
    var x = bb_get_world("pos_x");
    var z = bb_get_world("pos_z");

    if (code == "W") { z = z + 0.5; }
    if (code == "S") { z = z - 0.5; }
    if (code == "A") { x = x - 0.5; }
    if (code == "D") { x = x + 0.5; }

    bb_set_world("pos_x", x);
    bb_set_world("pos_z", z);
}

on tick(dt) {
    var x = bb_get_world("pos_x");
    var z = bb_get_world("pos_z");
    var score = bb_get_world("score");

    var coin = nearest_interact_id(x, z, 0.8);
    if (coin != nil) {
        score = score + 10;
        bb_set_world("score", score);
        set_prompt(format("得分：{}", score));
    }

    camera_set(x, 8, z - 10, x, 0, z, 45);
}
```

这个脚本演示了：

- 用世界黑板保存跨帧状态；
- 用 `on key` 读取按键；
- 用 `nearest_interact_id` 做距离查询；
- 用 `format` 拼提示文本；
- 用 `camera_set` 跟随玩家。

把脚本挂到任意实体上，事件填 `tick`，运行场景即可看到效果。

## 15. 2026-12-13 管道小鸟3D 无头实测补充

以下内容来自 `E:\becf\projects\管道小鸟3D` 的真实无头创建、编辑、Play 与 UI 抓帧；只记录本次实际执行成功的调用。

### 15.1 项目与场景

```powershell
& E:\becf\target\release\becf.exe `
  --new-project E:\becf\projects\管道小鸟3D `
  --name 管道小鸟3D --template 3d --scripts becf,lua,py

& E:\becf\target\release\becf.exe `
  --edit-script E:\becf\projects\管道小鸟3D\pipelines\bind_scripts.json
```

`--edit-script` 的 `scene` / `save` 建议写绝对路径；命令脚本位于 `pipelines\` 时，相对场景路径会按命令脚本目录解析。

本次场景实体 ID 由无头编辑日志固定：`Main Camera=0`、`Bird=3`、三组管道为 `4/5`、`6/7`、`8/9`。`set_pos_of`、`set_yaw_of` 使用数字实体 ID；UI 函数可以直接使用 UI 名称。

### 15.2 已验证的事件、状态与输入

- `on start()`：Play 开始时执行一次，用于重置分数、位置、管道和 UI。
- `on update(dt)`：绑定事件名 `update`；无头 Play 日志中每帧会调用 BECF、Lua、Python 各一次。
- 同一脚本 VM 的顶层 `var` 在 `on start` 后跨帧保留。管道小鸟用它保存 `bird_y`、`bird_vy`、`score`、管道 X 坐标和计分标记；不要在每帧 `update` 中重新初始化这些变量。
- `key_pressed("space")`、`key_pressed("r")`、`key_pressed("p")` 在 `--play-script` 的 `input` 帧注入下实测有效。
- 当前无头按键名表 `script_input::key_from_name` 尚未收录 `c`；直接注入 `c` 会报“键名不认识”。管道小鸟同时判断 `key_pressed("c") or key_pressed("p")`，其中 `p` 已在无头链路验证；真实窗口中的 C 键仍需引擎组确认事件接线。
- `ui_clicked("FlapButton")` 在 `--ui-capture` 的合成鼠标按下/抬起后实测有效：状态从 `READY` 变为 `PLAY`，`ReadyHUD` 被隐藏。

### 15.3 已验证的变换、UI 与字符串

```becf
set_pos_of(BIRD_ID, BIRD_X, bird_y, 0.0);
set_yaw_of(CAMERA_ID, 3.14159265);
ui_set_text("ScoreBridge", "" + score);
ui_set_text("ScoreHUD", "SCORE " + score);
ui_visible("FlapButton", true);
log("BIRD_SCORE score=" + score);
```

- 数字与字符串用 `+` 拼接时会自动转成字符串；本次 release 中 `str(score)` 曾在日志里得到 `nil`，因此管道小鸟没有使用 `str()`。
- `ui_set_text` 的文本参数应传字符串；数字请先通过 `"" + score` 或字符串拼接转换。
- `ui_visible(name, true/false)` 可切换按钮和提示文本。
- 隐藏的桥接文本（如 `ScoreBridge`、`StateBridge`）可作为 BECF 到 Lua/Python 的单向状态通道；Lua/Python 用 `ui_get_text` 读取。

### 15.4 玩法实现口径

管道小鸟没有依赖物理刚体或碰撞事件，而是在 BECF `update` 中完成：

1. 空格/按钮触发扇翅速度；
2. 重力积分与 Y 轴边界处理；
3. 管道 X 移动、回收和缺口 AABB 判定；
4. 越过管道中心时计分；
5. 死亡后写入 `OVER`，按 R 或点击重开按钮重置；
6. 相机在固定/跟随模式间切换。

实测证据位于 `E:\becf\docs\验收\pipeline-bird-20261213\`：300 帧得分 2、900 帧得分 9 且保持 `PLAY`、无输入落地后 `BIRD_DEAD reason=ground`、R 后回到 `READY`。

### 15.5 本次未验证或仍需引擎组确认

- `bb_set_world`、`bb_get_world`、`flag_set`、`flag_get`、`camera_set`、`on key` 未在管道小鸟的 `SceneRuntime` 无头链路中使用；不能把旧教程里的 C#/其他宿主示例直接视为当前 BECF 3D 宿主已验证。
- `--play-script` 只验证了键盘帧注入；`--ui-capture` 验证了合成鼠标点击。真实窗口鼠标事件到 `SceneRuntime::ui_pointer_input` 的接线、以及正式包运行时键盘输入，需要以打包后的实际窗口/冒烟日志继续确认。
