"""Expose explicitly selected LangChain BaseTool objects as AIOS tools."""
import importlib.util
import json
import sys

from langchain_core.tools import BaseTool


def load(path):
    spec = importlib.util.spec_from_file_location("aios_langchain_plugin", path)
    if spec is None or spec.loader is None:
        raise ValueError("cannot load LangChain tool module")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    selected = {}
    for tool in module.TOOLS:
        if not isinstance(tool, BaseTool) or tool.name in selected:
            raise ValueError("expected uniquely named LangChain BaseTool exports")
        public_schema = tool.tool_call_schema
        full_schema = tool.get_input_schema()
        if tool.return_direct or getattr(tool, "response_format", "content") != "content":
            raise ValueError("direct termination and model/artifact split require additional slot support")
        if isinstance(public_schema, dict):
            schema = public_schema
        else:
            if set(full_schema.model_fields) != set(public_schema.model_fields):
                raise ValueError("injected LangChain runtime fields have no AIOS binding")
            schema = public_schema.model_json_schema()
        selected[tool.name] = (tool, {
            "name": tool.name, "description": tool.description, "input_schema": schema,
        })
    return selected


tools = load(sys.argv[1])
for line in sys.stdin:
    frame = json.loads(line)
    response = {"v": 1, "id": frame["id"]}
    try:
        match frame["method"]:
            case "shutdown":
                response["value"] = None
            case "describe":
                response["value"] = ["tool"]
            case "tool.list":
                response["value"] = [schema for _, schema in tools.values()]
            case "tool.execute":
                args = frame["args"]
                tool, _ = tools[args["name"]]
                result = tool.invoke({"type": "tool_call", "name": tool.name,
                                      "id": args["id"], "args": args["arguments"]})
                if not hasattr(result, "content") or getattr(result, "artifact", None) is not None:
                    raise TypeError("LangChain graph command or artifact has no AIOS binding")
                response["value"] = {"data": result.content, "failed": result.status == "error"}
            case _:
                raise ValueError("unsupported LangChain adapter method")
        encoded = json.dumps(response)
    except Exception as exc:
        encoded = json.dumps({"v": 1, "id": frame["id"], "error": str(exc)})
    print(encoded, flush=True)
    if frame["method"] == "shutdown":
        break
