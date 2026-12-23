/* 合成的站点资源扩展：与真的资源包一样是 CPython 扩展模块，装载时执行同目录的 acceptance_sites.py。
 * 不含任何真实站点定义；只在验收的容器里挂载，见 docker/acceptance/run.py。 */
#include <Python.h>

static int load(PyObject *module) {
    static const char code[] =
        "from pathlib import Path as _P\n"
        "_p = _P(__spec__.origin).with_name('acceptance_sites.py')\n"
        "exec(compile(_p.read_text(encoding='utf-8'), str(_p), 'exec'), globals())\n";
    PyObject *globals = PyModule_GetDict(module);
    if (PyDict_SetItemString(globals, "__builtins__", PyEval_GetBuiltins()) < 0) {
        return -1;
    }
    PyObject *result = PyRun_String(code, Py_file_input, globals, globals);
    Py_XDECREF(result);
    return result == NULL ? -1 : 0;
}

static PyModuleDef_Slot slots[] = {{Py_mod_exec, load}, {0, NULL}};
static struct PyModuleDef definition = {PyModuleDef_HEAD_INIT, "sites", NULL, 0, NULL, slots, NULL, NULL, NULL};

PyMODINIT_FUNC PyInit_sites(void) { return PyModuleDef_Init(&definition); }
