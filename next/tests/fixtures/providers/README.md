# Provider fixtures

Every `*.sse` and `*.json` response body is hand-written from the public API documentation
(Anthropic Messages streaming, tool use, extended thinking, prompt caching and error events;
OpenAI Chat Completions streaming with `stream_options.include_usage`, function calling and
errors). Each `.sse` file says which part of the reference it follows on its first line, a
comment the SSE decoder skips. No file was recorded from a live service.

The request files (`*_request.json`, `*_second_request.json`) are the exact request bodies the
providers must produce for the conversations in `tests/providers.rs`; they are pretty-printed
here and compared after whitespace outside strings is removed.
