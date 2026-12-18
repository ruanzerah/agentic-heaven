'use strict';

/*
 * Ponte OpenAI Chat Completions <-> Responses API.
 *
 * Alguns providers (xingchi, jarvis, omnicc, freegg, turbo/openai-auto)
 * servem SOMENTE /v1/responses; o OpenCode (via @ai-sdk/openai-compatible)
 * fala /v1/chat/completions. A proxy traduz nos dois sentidos, incluindo
 * function calling (tools) e streaming SSE.
 *
 * O upstream e SEMPRE chamado com stream:true (jarvis exige streaming);
 * para clientes non-stream, o SSE e acumulado num chat.completion completo.
 */

function textOf(content) {
  if (typeof content === 'string') return content;
  if (Array.isArray(content)) {
    return content
      .filter((p) => p && (p.type === 'text' || typeof p === 'string'))
      .map((p) => (typeof p === 'string' ? p : p.text || ''))
      .join('');
  }
  if (content && typeof content === 'object' && typeof content.text === 'string') return content.text;
  return '';
}

// Chat messages -> Responses input + instructions
function chatToResponses(chatBody) {
  const input = [];
  let instructions = '';
  for (const m of chatBody.messages || []) {
    const role = m.role;
    if (role === 'system' || role === 'developer') {
      const t = textOf(m.content);
      if (t) instructions += `${t}\n`;
      continue;
    }
    if (role === 'tool') {
      input.push({
        type: 'function_call_output',
        call_id: m.tool_call_id || '',
        output: typeof m.content === 'string' ? m.content : textOf(m.content) || JSON.stringify(m.content),
      });
      continue;
    }
    if (role === 'assistant' && Array.isArray(m.tool_calls) && m.tool_calls.length > 0) {
      const t = textOf(m.content);
      if (t) {
        input.push({ type: 'message', role: 'assistant', content: [{ type: 'output_text', text: t }] });
      }
      for (const tc of m.tool_calls) {
        input.push({
          type: 'function_call',
          call_id: tc.id || '',
          name: (tc.function && tc.function.name) || '',
          arguments: (tc.function && tc.function.arguments) || '{}',
        });
      }
      continue;
    }
    const text = textOf(m.content);
    input.push({
      type: 'message',
      role: role === 'assistant' ? 'assistant' : 'user',
      content: [{ type: role === 'assistant' ? 'output_text' : 'input_text', text }],
    });
  }

  const out = { model: chatBody.model, input, stream: true };
  if (instructions.trim()) out.instructions = instructions.trim();
  if (chatBody.max_tokens) out.max_output_tokens = chatBody.max_tokens;
  if (chatBody.max_completion_tokens) out.max_output_tokens = chatBody.max_completion_tokens;
  if (typeof chatBody.temperature === 'number') out.temperature = chatBody.temperature;
  if (typeof chatBody.top_p === 'number') out.top_p = chatBody.top_p;
  if (typeof chatBody.parallel_tool_calls === 'boolean') out.parallel_tool_calls = chatBody.parallel_tool_calls;
  if (chatBody.reasoning_effort) out.reasoning = { effort: String(chatBody.reasoning_effort) };
  else if (chatBody.reasoning && typeof chatBody.reasoning === 'object') out.reasoning = chatBody.reasoning;
  if (Array.isArray(chatBody.tools) && chatBody.tools.length > 0) {
    out.tools = chatBody.tools
      .filter((t) => t && (t.type === 'function' || t.function))
      .map((t) => {
        const f = t.function || t;
        return { type: 'function', name: f.name, description: f.description || '', parameters: f.parameters || { type: 'object', properties: {} } };
      });
    if (chatBody.tool_choice) {
      const tc = chatBody.tool_choice;
      out.tool_choice = tc === 'auto' || tc === 'none' || tc === 'required'
        ? tc
        : { type: 'function', name: (tc.function && tc.function.name) || tc.name };
    }
  }
  return out;
}

function usageToChat(u) {
  if (!u) return undefined;
  const prompt = u.input_tokens ?? u.prompt_tokens ?? 0;
  const completion = u.output_tokens ?? u.completion_tokens ?? 0;
  return { prompt_tokens: prompt, completion_tokens: completion, total_tokens: u.total_tokens ?? prompt + completion };
}

function completionId() {
  return `chatcmpl-${Math.random().toString(36).slice(2, 12)}${Date.now().toString(36)}`;
}

function baseChunk(model, delta, finishReason) {
  return {
    id: completionId(),
    object: 'chat.completion.chunk',
    created: Math.floor(Date.now() / 1000),
    model,
    choices: [{ index: 0, delta, finish_reason: finishReason ?? null }],
  };
}

function finishOf(hasToolCalls) {
  return hasToolCalls ? 'tool_calls' : 'stop';
}

// Acumulador para clientes non-stream: consome eventos do Responses e no fim
// entrega um chat.completion fechado.
function makeCollector(model) {
  const state = { text: '', toolCalls: new Map(), tcOrder: [], usage: null, id: completionId(), created: Math.floor(Date.now() / 1000) };
  return {
    feed(event) {
      const t = event.type;
      if (t === 'response.output_text.delta') state.text += event.delta || '';
      else if (t === 'response.output_item.added' && event.item && event.item.type === 'function_call') {
        const idx = state.tcOrder.length;
        const tc = { index: idx, id: event.item.call_id || event.item.id || `call_${idx}`, name: event.item.name || '', args: '' };
        state.tcOrder.push(tc);
        state.toolCalls.set(event.item.id || tc.id, tc);
      } else if (t === 'response.function_call_arguments.delta') {
        const tc = state.toolCalls.get(event.item_id);
        if (tc) tc.args += event.delta || '';
      } else if (t === 'response.output_item.done' && event.item && event.item.type === 'function_call') {
        const tc = state.toolCalls.get(event.item.id) || state.toolCalls.get(event.item.call_id);
        if (tc) tc.args = event.item.arguments || tc.args;
        else {
          const idx = state.tcOrder.length;
          const ntc = { index: idx, id: event.item.call_id || event.item.id || `call_${idx}`, name: event.item.name || '', args: event.item.arguments || '{}' };
          state.tcOrder.push(ntc);
          state.toolCalls.set(event.item.id || ntc.id, ntc);
        }
      } else if (t === 'response.completed' || t === 'response.incomplete') {
        state.usage = usageToChat(event.response && event.response.usage);
      }
    },
    finish() {
      const message = { role: 'assistant', content: state.text || null };
      const toolCalls = state.tcOrder.map((tc) => ({
        id: tc.id, type: 'function', function: { name: tc.name, arguments: tc.args || '{}' },
      }));
      if (toolCalls.length > 0) message.tool_calls = toolCalls;
      const out = {
        id: state.id, object: 'chat.completion', created: state.created, model,
        choices: [{ index: 0, message, finish_reason: finishOf(toolCalls.length > 0) }],
      };
      if (state.usage) out.usage = state.usage;
      return out;
    },
  };
}

// Transformador SSE Responses -> SSE Chat (streaming).
// Retorna um manipulador: feed(dataLine) -> string de saida chat SSE ou ''.
function makeSseTransformer(model) {
  const tcByItemId = new Map();
  let nextIndex = 0;
  let hasToolCalls = false;
  let usage = null;
  let id = completionId();
  let created = Math.floor(Date.now() / 1000);

  return {
    feed(event) {
      const t = event.type;
      if (t === 'response.output_text.delta') {
        return sseLine(baseChunk(model, { role: 'assistant', content: event.delta || '' }, null));
      }
      if (t === 'response.output_item.added' && event.item && event.item.type === 'function_call') {
        hasToolCalls = true;
        const index = nextIndex++;
        const callId = event.item.call_id || event.item.id || `call_${index}`;
        tcByItemId.set(event.item.id || callId, { index, id: callId, name: event.item.name || '', emitted: false });
        return sseLine(baseChunk(model, {
          tool_calls: [{ index, id: callId, type: 'function', function: { name: event.item.name || '', arguments: '' } }],
        }, null));
      }
      if (t === 'response.function_call_arguments.delta') {
        const tc = tcByItemId.get(event.item_id);
        if (!tc) return '';
        tc.emitted = true;
        return sseLine(baseChunk(model, { tool_calls: [{ index: tc.index, function: { arguments: event.delta || '' } }] }, null));
      }
      if (t === 'response.output_item.done' && event.item && event.item.type === 'function_call') {
        const tc = tcByItemId.get(event.item.id);
        if (tc && !tc.emitted && event.item.arguments) {
          return sseLine(baseChunk(model, { tool_calls: [{ index: tc.index, function: { arguments: event.item.arguments } }] }, null));
        }
        return '';
      }
      if (t === 'response.completed' || t === 'response.incomplete') {
        usage = usageToChat(event.response && event.response.usage);
        const chunk = baseChunk(model, {}, finishOf(hasToolCalls));
        if (usage) chunk.usage = usage;
        chunk.choices[0].delta = {};
        return `${sseLine(chunk)}data: [DONE]\n\n`;
      }
      if (t === 'response.failed') {
        const err = (event.response && event.response.error) || { message: 'upstream failed' };
        return `${sseLine(baseChunk(model, {}, 'stop'))}data: {"error":${JSON.stringify(err)}}\n\ndata: [DONE]\n\n`;
      }
      return '';
    },
  };
}

function sseLine(obj) {
  return `data: ${JSON.stringify(obj)}\n\n`;
}

function contentPartsText(content) {
  return textOf(content);
}

// Responses API request -> Chat Completions request (providers chat-only).
function responsesToChat(body) {
  const messages = [];
  if (typeof body.instructions === 'string' && body.instructions.trim()) {
    messages.push({ role: 'system', content: body.instructions });
  }
  const input = body.input;
  const pushMessage = (role, content) => {
    const text = typeof content === 'string' ? content : contentPartsText(content);
    messages.push({ role: Array.isArray(content) ? role : role, content: text });
  };
  if (typeof input === 'string') {
    pushMessage('user', input);
  } else if (Array.isArray(input)) {
    for (const item of input) {
      if (!item || typeof item !== 'object') continue;
      if (item.type === 'message' || typeof item.role === 'string') {
        const role = item.role === 'assistant' ? 'assistant' : item.role === 'system' ? 'system' : 'user';
        const content = item.content;
        if (Array.isArray(content)) {
          const text = content.map((part) => {
            if (typeof part === 'string') return part;
            if (part && typeof part.text === 'string') return part.text;
            return '';
          }).join('');
          messages.push({ role, content: text });
        } else {
          messages.push({ role, content: textOf(content) });
        }
      } else if (item.type === 'function_call') {
        messages.push({
          role: 'assistant',
          content: null,
          tool_calls: [{
            id: item.call_id || item.id || 'call_0',
            type: 'function',
            function: { name: item.name || '', arguments: item.arguments || '{}' },
          }],
        });
      } else if (item.type === 'function_call_output') {
        messages.push({
          role: 'tool',
          tool_call_id: item.call_id || '',
          content: typeof item.output === 'string' ? item.output : JSON.stringify(item.output ?? ''),
        });
      }
    }
  }
  const out = { model: body.model, messages, stream: false };
  if (body.max_output_tokens) out.max_tokens = body.max_output_tokens;
  if (typeof body.temperature === 'number') out.temperature = body.temperature;
  if (typeof body.top_p === 'number') out.top_p = body.top_p;
  if (body.reasoning && body.reasoning.effort) out.reasoning_effort = body.reasoning.effort;
  if (Array.isArray(body.tools) && body.tools.length > 0) {
    out.tools = body.tools
      .filter((t) => t && (t.type === 'function' || t.function))
      .map((t) => {
        const f = t.function ? t.function : t;
        return { type: 'function', function: { name: f.name, description: f.description || '', parameters: f.parameters || { type: 'object', properties: {} } } };
      });
    if (body.tool_choice) {
      const tc = body.tool_choice;
      if (typeof tc === 'string') out.tool_choice = tc;
      else out.tool_choice = { type: 'function', function: { name: (tc.function && tc.function.name) || tc.name || '' } };
    }
  }
  return out;
}

function usageToResponses(u) {
  if (!u) return undefined;
  const input = u.prompt_tokens ?? u.input_tokens ?? 0;
  const output = u.completion_tokens ?? u.output_tokens ?? 0;
  return {
    input_tokens: input,
    output_tokens: output,
    total_tokens: u.total_tokens ?? input + output,
  };
}

// Chat Completions response -> Responses API response object.
function chatCompletionToResponse(chat, model) {
  const choice = (chat.choices && chat.choices[0]) || {};
  const message = choice.message || {};
  const output = [];
  const text = contentPartsText(message.content);
  if (text) {
    output.push({
      id: `msg_${Math.random().toString(36).slice(2, 10)}`,
      type: 'message',
      role: 'assistant',
      status: 'completed',
      content: [{ type: 'output_text', text, annotations: [] }],
    });
  }
  if (Array.isArray(message.tool_calls)) {
    for (const tc of message.tool_calls) {
      output.push({
        id: tc.id || `fc_${Math.random().toString(36).slice(2, 10)}`,
        type: 'function_call',
        call_id: tc.id || '',
        name: (tc.function && tc.function.name) || '',
        arguments: (tc.function && tc.function.arguments) || '{}',
        status: 'completed',
      });
    }
  }
  if (!output.length) {
    output.push({
      id: `msg_${Math.random().toString(36).slice(2, 10)}`,
      type: 'message',
      role: 'assistant',
      status: 'completed',
      content: [{ type: 'output_text', text: '', annotations: [] }],
    });
  }
  return {
    id: chat.id || `resp_${Math.random().toString(36).slice(2, 12)}`,
    object: 'response',
    created_at: chat.created || Math.floor(Date.now() / 1000),
    status: 'completed',
    model: model || chat.model || 'unknown',
    output,
    ...(chat.usage ? { usage: usageToResponses(chat.usage) } : {}),
  };
}

// Emite SSE de Responses a partir de uma resposta completa (clientes que pedem stream
// para providers chat-only recebem o resultado completo em eventos validos).
function responseToSse(response) {
  const lines = [];
  const emit = (obj) => lines.push(`event: ${obj.type}\ndata: ${JSON.stringify(obj)}\n\n`);
  emit({ type: 'response.created', response: { ...response, status: 'in_progress', output: [] } });
  for (const item of response.output || []) {
    if (item.type === 'message') {
      const text = (item.content || []).map((c) => (c && c.text) || '').join('');
      const part = { type: 'output_text', text: '', annotations: [] };
      emit({ type: 'response.output_item.added', item: { ...item, content: [part] }, output_index: 0 });
      if (text) emit({ type: 'response.output_text.delta', item_id: item.id, output_index: 0, content_index: 0, delta: text });
      emit({ type: 'response.output_text.done', item_id: item.id, output_index: 0, content_index: 0, text });
      emit({ type: 'response.output_item.done', item, output_index: 0 });
    } else if (item.type === 'function_call') {
      emit({ type: 'response.output_item.added', item: { ...item, arguments: '' }, output_index: 0 });
      emit({ type: 'response.function_call_arguments.delta', item_id: item.id, output_index: 0, delta: item.arguments || '' });
      emit({ type: 'response.function_call_arguments.done', item_id: item.id, output_index: 0, arguments: item.arguments || '' });
      emit({ type: 'response.output_item.done', item, output_index: 0 });
    }
  }
  emit({ type: 'response.completed', response });
  return lines.join('');
}

module.exports = {
  chatToResponses,
  responsesToChat,
  chatCompletionToResponse,
  responseToSse,
  makeSseTransformer,
  makeCollector,
  usageToChat,
  usageToResponses,
  textOf,
};
