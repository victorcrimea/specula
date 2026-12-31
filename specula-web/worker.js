// The stream worker: the same wasm as the page, with its own entry point.
// A page that names its glue in ?glue= and its wasm in ?wasm= gets the
// worker to load exactly those, so the two always match.
// A page that names ?module=1 posts its compiled wasm first, so the worker
// neither fetches nor compiles it again; without it in time, the URL.
const params = new URL(location.href).searchParams;
const glue = params.get("glue") ?? "./pkg/specula_web.js";
const wasm = params.get("wasm");
// A slow phone may take this long to compile the module it posts to us.
const MODULE_WAIT_MS = 10000;
const handed = params.has("module")
  ? new Promise((resolve) => {
      const take = (event) => {
        if (event.data instanceof WebAssembly.Module) {
          self.removeEventListener("message", take);
          resolve(event.data);
        }
      };
      self.addEventListener("message", take);
      setTimeout(() => {
        self.removeEventListener("message", take);
        resolve(null);
      }, MODULE_WAIT_MS);
    })
  : Promise.resolve(null);
const { default: init, worker_main } = await import(new URL(glue, location.href).href);
const module = await handed;
const source = module ?? (wasm === null ? undefined : new URL(wasm, location.href).href);
await init(source === undefined ? undefined : { module_or_path: source });
worker_main();
