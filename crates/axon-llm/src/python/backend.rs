//! PyO3 绑定:将 `OpenAICompatBackend` 暴露给 Python
//!
//! `PyLLMBackend` 持有内部 backend + tokio runtime,使 Python 端可以同步
//! 调用 `chat()` / `chat_with_tools()`,内部把 async 调用桥到 sync。
//!
//! ## Python 用法
//!
//! ```python
//! from axon_quant._native.llm import make_backend, LLMMessage
//!
//! backend = make_backend({
//!     "backends": [{
//!         "base_url": "https://x.com/v1",
//!         "api_key": "sk-xxx",
//!         "model": "gpt-4o-mini",
//!     }],
//! })
//! resp = backend.chat([LLMMessage("user", "Hi!")])
//! # 或者直接传 dict(更贴近 OpenAI 原生消息结构)
//! resp = backend.chat([{"role": "user", "content": "Hi!"}])
//! print(resp["content"])
//! ```

#![allow(unsafe_op_in_unsafe_fn)]
#![allow(clippy::useless_conversion)]

use std::pin::Pin;
use std::sync::Arc;

use futures_core::Stream;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_async_runtimes::tokio::future_into_py;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;

use crate::backend::{LLMBackend, LLMError, ToolDefinition};
use crate::backends::{OpenAICompatBackend, TokenDelta};
use crate::types::{LLMResponse, Message};

use super::helpers::pythonize;

/// 类型擦除后的 LLM 流(`'static + Send`),供 `PyLLMStream` 跨 `__anext__` 调用持有
type BoxedLLMStream = Pin<Box<dyn Stream<Item = Result<TokenDelta, LLMError>> + Send>>;

// ─── dict 构建 helper(sync / async 共用) ─────────────────────

/// 把 `LLMResponse` 转成 chat 返回 dict(content / reasoning_content / finish_reason / tokens)
fn build_chat_dict(py: Python<'_>, resp: LLMResponse) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("content", resp.content.unwrap_or_default())?;
    dict.set_item(
        "reasoning_content",
        resp.reasoning_content.unwrap_or_default(),
    )?;
    dict.set_item("finish_reason", format!("{:?}", resp.finish_reason))?;
    dict.set_item("prompt_tokens", resp.token_usage.prompt_tokens)?;
    dict.set_item("completion_tokens", resp.token_usage.completion_tokens)?;
    dict.set_item("total_tokens", resp.token_usage.total_tokens)?;
    Ok(dict)
}

/// 把 `LLMResponse` 转成 chat_with_tools 返回 dict(额外含 tool_calls JSON)
fn build_chat_with_tools_dict(py: Python<'_>, resp: LLMResponse) -> PyResult<Bound<'_, PyDict>> {
    // tool_calls 序列化为 JSON 字符串(避免暴露 Rust ToolCall 结构给 Python)
    let tool_calls_json = match &resp.tool_calls {
        Some(calls) => serde_json::to_string(calls)
            .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?,
        None => "null".to_string(),
    };
    let dict = build_chat_dict(py, resp)?;
    dict.set_item("tool_calls", tool_calls_json)?;
    Ok(dict)
}

/// Python 端可见的 LLM backend 包装
///
/// 内部持有一个 `OpenAICompatBackend` + 一个 `tokio::runtime::Runtime`,
/// 通过 `block_on` 桥接 async → sync,使 Python 端能直接同步调用 `chat()`。
///
/// `skip_from_py_object`:Python 端只通过构造函数创建该类,
/// 不允许从 dict 自动转换(避免 PyO3 0.28 派生 deprecation warning)。
#[pyclass(name = "LLMBackend", skip_from_py_object)]
#[derive(Clone)]
pub struct PyLLMBackend {
    /// 内部 backend(用 Mutex 包装以便未来支持可重入)
    pub(crate) inner: Arc<Mutex<OpenAICompatBackend>>,
    /// 独占的 tokio runtime
    pub(crate) runtime: Arc<tokio::runtime::Runtime>,
}

#[pymethods]
impl PyLLMBackend {
    /// 同步 chat:Python list[`LLMMessage` | dict] → Rust `Message[]` → LLM → Python dict
    ///
    /// 每条消息可以是 `LLMMessage` 实例,也可以是包含 `role`/`content` 的 dict
    /// (允许可选字段 `tool_call_id` / `tool_calls`,后者为 JSON 字符串)。
    fn chat<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        // 解析段（parse_py_message 触碰 Python dict/list），持 GIL 在前；
        // block_on LLM HTTP 请求为纯 Rust IO 长耗时段，detach 释放 GIL；
        // 返回 dict 构造持 GIL
        let mut msgs: Vec<Message> = Vec::with_capacity(messages.len());
        for m in &messages {
            msgs.push(parse_py_message(m)?);
        }

        let backend = self.inner.clone();
        let resp = py.detach(|| {
            self.runtime
                .block_on(async move { backend.lock().await.complete(&msgs).await })
                .map_err(map_err)
        })?;

        build_chat_dict(py, resp)
    }

    /// 异步 chat:同 `chat()`,但返回 awaitable,不阻塞 Python 事件循环
    ///
    /// ```python
    /// resp = await backend.chat_async([{"role": "user", "content": "hi"}])
    /// ```
    fn chat_async<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let msgs = parse_messages(&messages)?;
        let backend = self.inner.clone();
        // future 在 pyo3-async-runtimes 的全局 tokio runtime 上执行;
        // LLMError 跨 await 持有(Send),PyErr 仅在末尾 with_gil 内构造
        future_into_py(py, async move {
            let result = backend.lock().await.complete(&msgs).await;
            Python::attach(|py| match result {
                Ok(resp) => build_chat_dict(py, resp).map(Bound::unbind),
                Err(e) => Err(map_err(e)),
            })
        })
    }

    /// 同步 chat_with_tools:带工具定义(OpenAI Function Calling)
    ///
    /// `messages`: 同 `chat()`,每条是 `LLMMessage` 或含 role/content 的 dict。
    /// `tools`: list[dict],每个 dict 必含 `name`/`parameters`(JSON Schema),
    ///         可选 `description`。
    ///
    /// 返回 dict:
    ///   - `content`: 文本内容(仅工具调用时可能为空)
    ///   - `tool_calls`: JSON 字符串(`[{"id","function_name","arguments"}]`),无则为 "null"
    ///   - `finish_reason`: Stop / ToolCalls / Length / ContentFilter
    ///   - `prompt_tokens` / `completion_tokens` / `total_tokens`
    fn chat_with_tools<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<Bound<'py, PyAny>>,
        tools: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        // 同 chat：解析段持 GIL 在前，block_on LLM HTTP 段 detach 释放 GIL
        let mut msgs: Vec<Message> = Vec::with_capacity(messages.len());
        for m in &messages {
            msgs.push(parse_py_message(m)?);
        }

        let mut tool_defs: Vec<ToolDefinition> = Vec::with_capacity(tools.len());
        for t in &tools {
            tool_defs.push(parse_py_tool_definition(py, t)?);
        }

        let backend = self.inner.clone();
        let resp = py
            .detach(|| {
                self.runtime.block_on(async move {
                    backend
                        .lock()
                        .await
                        .complete_with_tools(&msgs, &tool_defs)
                        .await
                })
            })
            .map_err(map_err)?;

        build_chat_with_tools_dict(py, resp)
    }

    /// 异步 chat_with_tools:同 `chat_with_tools()`,但返回 awaitable,不阻塞事件循环
    ///
    /// ```python
    /// resp = await backend.chat_with_tools_async(msgs, tools)
    /// ```
    fn chat_with_tools_async<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<Bound<'py, PyAny>>,
        tools: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let msgs = parse_messages(&messages)?;
        let mut tool_defs: Vec<ToolDefinition> = Vec::with_capacity(tools.len());
        for t in &tools {
            tool_defs.push(parse_py_tool_definition(py, t)?);
        }

        let backend = self.inner.clone();
        future_into_py(py, async move {
            let result = backend
                .lock()
                .await
                .complete_with_tools(&msgs, &tool_defs)
                .await;
            Python::attach(|py| match result {
                Ok(resp) => build_chat_with_tools_dict(py, resp).map(Bound::unbind),
                Err(e) => Err(map_err(e)),
            })
        })
    }

    /// 同步 stream_chat:流式 chat completion,收集全部 `TokenDelta` 并转成 Python dict 列表
    ///
    /// `messages`: 同 `chat()`。
    ///
    /// 注意:为简化 PyO3 桥接,本方法**一次性收集整个流**再返回(非低延迟逐 chunk 推送);
    /// 真正的"边生成边推"留待后续用 channel/generator 桥实现。
    ///
    /// 返回 `list[dict]`,每个 dict 含 `type` 字段表示增量类型:
    ///   - `{"type": "content", "content": str}`
    ///   - `{"type": "reasoning", "content": str}`
    ///   - `{"type": "tool_call_start", "id": str, "name": str}`
    ///   - `{"type": "tool_call_delta", "id": str, "arguments": str}`
    ///   - `{"type": "done", "finish_reason": str}`
    fn stream_chat<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<Bound<'py, PyAny>>,
    ) -> PyResult<Vec<Bound<'py, PyDict>>> {
        // 同 chat：解析段持 GIL 在前；block_on 一次性消费整个 SSE 流为
        // 纯 Rust IO 段，detach 释放 GIL；list 构造持 GIL
        let mut msgs: Vec<Message> = Vec::with_capacity(messages.len());
        for m in &messages {
            msgs.push(parse_py_message(m)?);
        }

        let backend = self.inner.clone();
        // block_on 一次性消费整个 SSE 流;item 为 Result<TokenDelta, LLMError>
        let deltas: Result<Vec<TokenDelta>, LLMError> = py.detach(|| {
            self.runtime.block_on(async move {
                // stream_complete 返回的 async_stream 类型不实现 Unpin,需 pin! 后才能 next()
                let mut stream = std::pin::pin!(backend.lock().await.stream_complete(&msgs));
                let mut out: Vec<TokenDelta> = Vec::new();
                while let Some(item) = stream.next().await {
                    out.push(item?);
                }
                Ok(out)
            })
        });

        let deltas = deltas.map_err(map_err)?;
        let mut result = Vec::with_capacity(deltas.len());
        for d in deltas {
            result.push(delta_to_pydict(py, d)?);
        }
        Ok(result)
    }

    /// 异步流式 chat:返回异步迭代器,支持 `async for chunk in ...` 逐 chunk 实时消费
    ///
    /// 与同步 `stream_chat` 不同,本方法**不预先收集整个流**,而是每个 `__anext__`
    /// 取一个 `TokenDelta` 转 dict,实现"边生成边推送"。
    ///
    /// ```python
    /// async for chunk in backend.stream_chat_async(msgs):
    ///     if chunk["type"] == "content":
    ///         print(chunk["content"], end="")
    /// ```
    ///
    /// chunk dict 结构与 `stream_chat` 元素一致:
    ///   - `{"type": "content", "content": str}`
    ///   - `{"type": "reasoning", "content": str}`
    ///   - `{"type": "tool_call_start", "id": str, "name": str}`
    ///   - `{"type": "tool_call_delta", "id": str, "arguments": str}`
    ///   - `{"type": "done", "finish_reason": str}`
    ///
    /// 流结束抛 `StopAsyncIteration`(async for 自动终止);流中错误抛 `RuntimeError`。
    fn stream_chat_async(&self, messages: Vec<Bound<'_, PyAny>>) -> PyResult<PyLLMStream> {
        let msgs = parse_messages(&messages)?;
        // stream_complete 返回 'static 流(内部已克隆所有字段,不借用 self),
        // 锁仅在创建流的瞬间持有 → 多个并发流不会互相阻塞
        let inner = self.inner.clone();
        let stream: BoxedLLMStream = self.runtime.block_on(async move {
            let backend = inner.lock().await;
            Box::pin(backend.stream_complete(&msgs)) as BoxedLLMStream
        });
        Ok(PyLLMStream::new(stream))
    }

    /// 字符串表示
    fn __repr__(&self) -> String {
        "LLMBackend(OpenAICompatBackend)".to_string()
    }
}

/// 异步流迭代器:`async for chunk in backend.stream_chat_async(...)` 逐 chunk 产出
///
/// 内部持有一个类型擦除的 `'static + Send` 流;每次 `__anext__` 返回 awaitable,
/// await 时在全局 tokio runtime 上取下一个 `TokenDelta` 并转 dict。
#[pyclass(name = "LLMStream")]
pub struct PyLLMStream {
    /// 流状态(用 Mutex 包装以便跨 `__anext__` 调用持有;Send + 'static)
    stream: Arc<Mutex<BoxedLLMStream>>,
}

impl PyLLMStream {
    fn new(stream: BoxedLLMStream) -> Self {
        Self {
            stream: Arc::new(Mutex::new(stream)),
        }
    }
}

#[pymethods]
impl PyLLMStream {
    fn __aiter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// 取下一个 chunk;流结束抛 `StopAsyncIteration`,错误抛 `RuntimeError`
    fn __anext__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        future_into_py(py, async move {
            // 取下一个 delta;None → 流结束
            let next = stream.lock().await.next().await;
            Python::attach(|py| match next {
                None => Err(pyo3::exceptions::PyStopAsyncIteration::new_err(
                    "stream exhausted",
                )),
                Some(Ok(delta)) => delta_to_pydict(py, delta).map(Bound::unbind),
                Some(Err(e)) => Err(map_err(e)),
            })
        })
    }
}

/// 把 Rust `LLMError` 转为 Python 异常
fn map_err(e: LLMError) -> PyErr {
    pyo3::exceptions::PyRuntimeError::new_err(e.to_string())
}

/// 批量解析 Python 消息列表为 Rust `Message`(sync / async 方法共用)
fn parse_messages(messages: &[Bound<'_, PyAny>]) -> PyResult<Vec<Message>> {
    let mut msgs: Vec<Message> = Vec::with_capacity(messages.len());
    for m in messages {
        msgs.push(parse_py_message(m)?);
    }
    Ok(msgs)
}

/// 解析单条 Python 消息,接受 `LLMMessage` 或 dict
fn parse_py_message(obj: &Bound<'_, PyAny>) -> PyResult<Message> {
    // 优先尝试 `LLMMessage` 实例(精确类型路径)
    if let Ok(pym) = obj.extract::<PyMessage>() {
        return Ok(pym.into());
    }
    // 回退到 dict
    if let Ok(d) = obj.cast::<PyDict>() {
        let role: String = d
            .get_item("role")?
            .and_then(|v| v.extract().ok())
            .ok_or_else(|| {
                pyo3::exceptions::PyValueError::new_err("dict message missing 'role'")
            })?;
        let content: String = d
            .get_item("content")?
            .and_then(|v| v.extract().ok())
            .unwrap_or_default();
        let tool_call_id: Option<String> = d
            .get_item("tool_call_id")?
            .and_then(|v| v.extract().ok())
            .flatten();
        let tool_calls: Option<String> = d
            .get_item("tool_calls")?
            .and_then(|v| v.extract().ok())
            .flatten();
        return Ok(Message::from(PyMessage {
            role,
            content,
            tool_call_id,
            tool_calls,
        }));
    }
    Err(pyo3::exceptions::PyTypeError::new_err(
        "each message must be LLMMessage or dict",
    ))
}

/// 解析单个 Python 工具定义为 `ToolDefinition`
///
/// Python 端传入 dict:`{"name": str, "description"?: str, "parameters": {...}}`。
/// `parameters` 是 JSON Schema(dict),用 `pythonize` 转成 `serde_json::Value`。
fn parse_py_tool_definition(py: Python<'_>, obj: &Bound<'_, PyAny>) -> PyResult<ToolDefinition> {
    let d = obj.cast::<PyDict>().map_err(|_| {
        pyo3::exceptions::PyTypeError::new_err(
            "tool must be a dict with name/description/parameters",
        )
    })?;

    let name: String = d
        .get_item("name")?
        .and_then(|v| v.extract::<String>().ok())
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("tool dict missing 'name'"))?;

    let description: String = d
        .get_item("description")?
        .and_then(|v| v.extract::<String>().ok())
        .unwrap_or_default();

    let parameters: serde_json::Value = match d.get_item("parameters")? {
        Some(p) => pythonize(py, &p)?,
        None => serde_json::Value::Object(serde_json::Map::new()),
    };

    Ok(ToolDefinition {
        name,
        description,
        parameters,
    })
}

/// 把单个 `TokenDelta` 转成 Python dict(供 `stream_chat` 使用)
fn delta_to_pydict(py: Python<'_>, d: TokenDelta) -> PyResult<Bound<'_, PyDict>> {
    let dict = PyDict::new(py);
    match d {
        TokenDelta::Content(s) => {
            dict.set_item("type", "content")?;
            dict.set_item("content", s)?;
        }
        TokenDelta::Reasoning(s) => {
            dict.set_item("type", "reasoning")?;
            dict.set_item("content", s)?;
        }
        TokenDelta::ToolCallStart { id, name } => {
            dict.set_item("type", "tool_call_start")?;
            dict.set_item("id", id)?;
            dict.set_item("name", name)?;
        }
        TokenDelta::ToolCallDelta {
            id,
            arguments_delta,
        } => {
            dict.set_item("type", "tool_call_delta")?;
            dict.set_item("id", id)?;
            dict.set_item("arguments", arguments_delta)?;
        }
        TokenDelta::Done { finish_reason } => {
            dict.set_item("type", "done")?;
            dict.set_item("finish_reason", finish_reason)?;
        }
    }
    Ok(dict)
}

/// Python 端消息 DTO
///
/// 简化设计:role / content / tool_call_id / tool_calls(JSON 字符串)
/// 暴露为 `pyclass` 以便 Python 端可以直接构造。
///
/// `#[pyclass(from_py_object)]`:pyo3 0.28 起需要显式 opt-in FromPyObject
/// 才能在 `chat(messages: Vec<LLMMessage>)` 等函数签名中提取 pyclass 值。
#[pyclass(name = "LLMMessage", from_py_object)]
#[derive(Debug, Clone)]
pub struct PyMessage {
    /// role:"system" | "user" | "assistant" | "tool"
    pub role: String,
    /// content 文本
    pub content: String,
    /// tool result 关联的 tool_call_id(可选)
    pub tool_call_id: Option<String>,
    /// tool_calls JSON 字符串(可选)
    pub tool_calls: Option<String>,
}

#[pymethods]
impl PyMessage {
    /// 构造 LLMMessage
    ///
    /// `tool_calls` 是 JSON 字符串(避免暴露 Rust 类型给 Python)。
    #[new]
    #[pyo3(signature = (role, content, tool_call_id=None, tool_calls=None))]
    fn new(
        role: String,
        content: String,
        tool_call_id: Option<String>,
        tool_calls: Option<String>,
    ) -> Self {
        Self {
            role,
            content,
            tool_call_id,
            tool_calls,
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "LLMMessage(role={}, content={:?}{})",
            self.role,
            self.content,
            self.tool_call_id
                .as_ref()
                .map(|id| format!(", tool_call_id={id}"))
                .unwrap_or_default()
        )
    }
}

impl From<PyMessage> for Message {
    fn from(p: PyMessage) -> Self {
        let role = match p.role.as_str() {
            "system" => crate::types::Role::System,
            "assistant" => crate::types::Role::Assistant,
            "tool" => crate::types::Role::Tool,
            _ => crate::types::Role::User,
        };
        // tool_calls JSON 反序列化(失败则忽略)
        let tcs = p.tool_calls.and_then(|s| serde_json::from_str(&s).ok());
        Message {
            role,
            content: p.content,
            tool_call_id: p.tool_call_id,
            tool_calls: tcs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Role;
    use pretty_assertions::assert_eq;

    /// `PyMessage → Message` 角色映射覆盖测试:
    /// 验证 4 个 role 都正确,未知 role 降级为 User。
    #[test]
    fn py_message_role_mapping_covers_all_known_roles() {
        for (input_role, expected) in [
            ("system", Role::System),
            ("user", Role::User),
            ("assistant", Role::Assistant),
            ("tool", Role::Tool),
        ] {
            let m: Message =
                PyMessage::new(input_role.to_string(), "hi".to_string(), None, None).into();
            assert_eq!(m.role, expected, "input role: {input_role}");
        }

        // 未知 role 降级为 User(防御性默认值,避免下游 panic)
        let m: Message = PyMessage::new("alien".to_string(), "hi".to_string(), None, None).into();
        assert_eq!(m.role, Role::User);
    }

    /// `tool_calls` JSON 字段正确反序列化为 `Vec<ToolCall>`,
    /// 非法 JSON 必须降级为 `None`(不抛错),保持向后兼容。
    #[test]
    fn py_message_tool_calls_json_roundtrip() {
        // 合法 JSON(ToolCall 字段:id / function_name / arguments)
        let json = r#"[{"id":"t1","function_name":"foo","arguments":"{}"}]"#;
        let m: Message = PyMessage::new(
            "assistant".to_string(),
            "call".to_string(),
            None,
            Some(json.to_string()),
        )
        .into();
        let tcs = m.tool_calls.expect("tool_calls should be Some");
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0].id, "t1");
        assert_eq!(tcs[0].function_name, "foo");
        assert_eq!(tcs[0].arguments, "{}");

        // 非法 JSON → None
        let m: Message = PyMessage::new(
            "assistant".to_string(),
            "x".to_string(),
            None,
            Some("not json".to_string()),
        )
        .into();
        assert!(m.tool_calls.is_none());
    }

    /// `tool_call_id` 直接透传
    #[test]
    fn py_message_tool_call_id_pass_through() {
        let m: Message = PyMessage::new(
            "tool".to_string(),
            "result".to_string(),
            Some("abc".to_string()),
            None,
        )
        .into();
        assert_eq!(m.tool_call_id.as_deref(), Some("abc"));
        assert_eq!(m.content, "result");
    }

    /// `__repr__` 应至少包含 role + content,方便调试
    #[test]
    fn py_message_repr_contains_role_and_content() {
        let p = PyMessage::new("user".to_string(), "hello".to_string(), None, None);
        let r = p.__repr__();
        assert!(r.contains("user"), "repr: {r}");
        assert!(r.contains("hello"), "repr: {r}");
    }
}
