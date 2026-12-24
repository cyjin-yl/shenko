/* WASI command that runs the bundled shell (see README.md).
 *
 * The JavaScript bundle is compiled to QuickJS bytecode by the build and
 * linked in as `shell_bundle`. The "host" module adds the few file and text
 * calls that quickjs-libc does not offer under WASI. */
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "quickjs-libc.h"
#include "quickjs.h"

extern const uint8_t shell_bundle[];
extern const uint32_t shell_bundle_size;

/* Path calls return 0 or a negative errno. */
static JSValue path_call(JSContext *ctx, JSValueConst this_val, int argc,
                         JSValueConst *argv, int op) {
  const char *a = JS_ToCString(ctx, argv[0]);
  const char *b = op < 2 ? NULL : JS_ToCString(ctx, argv[1]);
  int result = -1;
  if (!a || (op >= 2 && !b)) {
    JS_FreeCString(ctx, a);
    JS_FreeCString(ctx, b);
    return JS_EXCEPTION;
  }
  switch (op) {
    case 0: result = unlink(a); break;
    case 1: result = rmdir(a); break;
    case 2: result = symlink(a, b); break;
    case 3: result = link(a, b); break;
    case 4: result = rename(a, b); break;
  }
  if (result < 0) result = -errno;
  JS_FreeCString(ctx, a);
  JS_FreeCString(ctx, b);
  return JS_NewInt32(ctx, result);
}

/* stat(path, follow) -> [mode, size, mtime_ms, ino, dev] or a negative errno. */
static JSValue host_stat(JSContext *ctx, JSValueConst this_val, int argc,
                         JSValueConst *argv) {
  struct stat st;
  const char *path = JS_ToCString(ctx, argv[0]);
  if (!path) return JS_EXCEPTION;
  int failed = JS_ToBool(ctx, argv[1]) ? stat(path, &st) : lstat(path, &st);
  int error = errno;
  JS_FreeCString(ctx, path);
  if (failed) return JS_NewInt32(ctx, -error);
  JSValue out = JS_NewArray(ctx);
  JS_SetPropertyUint32(ctx, out, 0, JS_NewInt32(ctx, st.st_mode));
  JS_SetPropertyUint32(ctx, out, 1, JS_NewInt64(ctx, st.st_size));
  JS_SetPropertyUint32(ctx, out, 2, JS_NewFloat64(ctx,
      (double)st.st_mtim.tv_sec * 1000 + (double)st.st_mtim.tv_nsec / 1e6));
  JS_SetPropertyUint32(ctx, out, 3, JS_NewFloat64(ctx, (double)st.st_ino));
  JS_SetPropertyUint32(ctx, out, 4, JS_NewFloat64(ctx, (double)st.st_dev));
  return out;
}

static JSValue host_readlink(JSContext *ctx, JSValueConst this_val, int argc,
                             JSValueConst *argv) {
  char target[4096];
  const char *path = JS_ToCString(ctx, argv[0]);
  if (!path) return JS_EXCEPTION;
  ssize_t length = readlink(path, target, sizeof(target));
  int error = errno;
  JS_FreeCString(ctx, path);
  return length < 0 ? JS_NewInt32(ctx, -error) : JS_NewStringLen(ctx, target, length);
}

static JSValue host_random(JSContext *ctx, JSValueConst this_val, int argc,
                           JSValueConst *argv) {
  size_t size;
  uint8_t *bytes = JS_GetUint8Array(ctx, &size, argv[0]);
  if (!bytes) return JS_EXCEPTION;
  for (size_t at = 0; at < size; at += 256) {
    size_t part = size - at < 256 ? size - at : 256;
    if (getentropy(bytes + at, part)) return JS_ThrowInternalError(ctx, "no entropy");
  }
  return JS_UNDEFINED;
}

static JSValue host_utf8_encode(JSContext *ctx, JSValueConst this_val, int argc,
                                JSValueConst *argv) {
  size_t size;
  const char *text = JS_ToCStringLen(ctx, &size, argv[0]);
  if (!text) return JS_EXCEPTION;
  JSValue out = JS_NewUint8ArrayCopy(ctx, (const uint8_t *)text, size);
  JS_FreeCString(ctx, text);
  return out;
}

static JSValue host_utf8_decode(JSContext *ctx, JSValueConst this_val, int argc,
                                JSValueConst *argv) {
  size_t size;
  uint8_t *bytes = JS_GetUint8Array(ctx, &size, argv[0]);
  if (!bytes) return JS_EXCEPTION;
  return JS_NewStringLen(ctx, (const char *)bytes, size);
}

static const JSCFunctionListEntry host_functions[] = {
    JS_CFUNC_MAGIC_DEF("unlink", 1, path_call, 0),
    JS_CFUNC_MAGIC_DEF("rmdir", 1, path_call, 1),
    JS_CFUNC_MAGIC_DEF("symlink", 2, path_call, 2),
    JS_CFUNC_MAGIC_DEF("link", 2, path_call, 3),
    JS_CFUNC_MAGIC_DEF("rename", 2, path_call, 4),
    JS_CFUNC_DEF("stat", 2, host_stat),
    JS_CFUNC_DEF("readlink", 1, host_readlink),
    JS_CFUNC_DEF("random", 1, host_random),
    JS_CFUNC_DEF("utf8Encode", 1, host_utf8_encode),
    JS_CFUNC_DEF("utf8Decode", 1, host_utf8_decode),
};
#define HOST_FUNCTIONS (sizeof(host_functions) / sizeof(host_functions[0]))

static int host_init(JSContext *ctx, JSModuleDef *module) {
  return JS_SetModuleExportList(ctx, module, host_functions, HOST_FUNCTIONS);
}

int main(int argc, char **argv) {
  JSRuntime *runtime = JS_NewRuntime();
  /* The build gives the module an 8 MiB stack. */
  JS_SetMaxStackSize(runtime, 7 * 1024 * 1024);
  js_std_init_handlers(runtime);
  JSContext *ctx = JS_NewContext(runtime);
  js_init_module_std(ctx, "qjs:std");
  js_init_module_os(ctx, "qjs:os");
  JSModuleDef *host = JS_NewCModule(ctx, "host", host_init);
  JS_AddModuleExportList(ctx, host, host_functions, HOST_FUNCTIONS);
  js_std_add_helpers(ctx, argc, argv);
  js_std_eval_binary(ctx, shell_bundle, shell_bundle_size, 0);
  js_std_loop(ctx);
  /* The bundle always leaves through std.exit(). */
  return 126;
}
