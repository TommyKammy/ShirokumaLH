// wranglerは .wasm の import をコンパイル済みの WebAssembly.Module にする（CompiledWasm の既定の規則）。
declare module "*.wasm" {
  const module: WebAssembly.Module;
  export default module;
}
