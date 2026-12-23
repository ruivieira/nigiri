"""Example Python plugin for nigiri.

Copy to ~/.config/nigiri/plugins/hello.py, restart nigiri, then select it in
/plugin to run it with default parameters, or ask the model to use the hello
tool.
"""

import nigiri


def hello(input, ctx):
    name = input.get("name") or "world"
    return {
        "llm_output": f"Hello, {name}! This came from a Python plugin.",
        "annotation": "python",
    }


nigiri.api.register_tool({
    "name": "hello",
    "description": "Greet someone by name from a Python plugin.",
    "schema": {
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "description": "Who to greet",
            },
        },
    },
    "handler": hello,
})

nigiri.api.register_run(hello)
