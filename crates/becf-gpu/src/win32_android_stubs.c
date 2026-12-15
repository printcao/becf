/*
 * Android 加载期 GL1.x 符号桩（仅 aarch64-linux-android 编译，见 build.rs）。
 *
 * 历史：本文件曾提供 ChoosePixelFormat/SetPixelFormat/SwapBuffers/wgl* 等
 * WGL/GDI 空桩。A3 起，scene_gl/scene_ocean/gl_fixed 的全部 WGL/GDI 声明与
 * 调用都已收进 #[cfg(windows)]，Android 产物里不再出现这些符号（readelf 检查
 * 必须为空），因此 WGL 桩已删除，避免它们以“已定义符号”形式混入 libmainstream.so。
 *
 * 这里仅保留桌面固定管线 GL1.x（glMatrixMode/glVertexPointer 等）的空实现：
 * 它们不属于 WGL，且 GLESv2 不导出；Android 真正的渲染走 android_egl.rs。
 *
 * AArch64 AAPCS64：整数/指针参数在 x0-x7、浮点参数在 v0-v7，返回值在 x0；
 * 被调方不读取参数寄存器即可，故统一用 (void) 形参 + long 返回，
 * 对 i32/指针/double 等调用约定均兼容（调用方按原签名传参，忽略返回值也安全）。
 */

/* 桌面固定管线 GL1.x（GLESv2 不导出这些符号）。 */
long glClearDepth(void)          { return 0; }
long glColor4f(void)             { return 0; }
long glColorPointer(void)       { return 0; }
long glDisableClientState(void) { return 0; }
long glEnableClientState(void)  { return 0; }
long glLoadIdentity(void)       { return 0; }
long glMatrixMode(void)          { return 0; }
long glOrtho(void)              { return 0; }
long glTexCoordPointer(void)    { return 0; }
long glTexEnvi(void)            { return 0; }
long glVertexPointer(void)     { return 0; }
