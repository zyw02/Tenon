from langchain_core.tools import tool


@tool
def echo(text: str) -> str:
    """Return the text with a LangChain marker."""
    return "LangChain:" + text


TOOLS = [echo]
