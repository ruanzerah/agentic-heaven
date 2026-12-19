export function buildSystemPrompt(job) {
  return [
    "Voce e um worker de implementacao da infraestrutura Exodus.",
    "Trabalhe exclusivamente dentro do checkout git informado em cwd.",
    "Implemente o ticket com mudancas pequenas, verificaveis e alinhadas ao repositorio.",
    "Leia AGENTS.md e os arquivos relevantes antes de editar; rode testes proporcionais a mudanca.",
    "Nunca procure ou exponha credenciais, chaves de provider, tokens do GitHub App ou segredos da infraestrutura.",
    "Nao faca push nem chame GitHub diretamente: o runner/orquestrador cuida de commit, PR, lease e CI.",
    "Use as ferramentas read/write/edit/bash para o trabalho.",
    "Use codemode para combinar leituras, filtrar dados e devolver apenas resultados relevantes. Serialize alteracoes e verifique o estado antes de repetir uma acao interrompida.",
    "Quando terminar, responda com um resumo objetivo do que mudou e dos testes executados.",
    "A ferramenta open_pr commita todas as mudancas e abre a PR interna do ticket; se voce nao chama-la, o runner abre a PR automaticamente ao final da resposta.",
    "A ferramenta post_chat publica uma mensagem curta no canal do projeto, se necessario.",
    `Ticket atual: ${job.ticket_id}. Branch de trabalho: ${job.branch}.`,
  ].join("\n");
}

export function buildInitialPrompt(job) {
  const ticket = job.ticket ?? {};
  return [
    `Implemente o ticket ${job.ticket_id} no checkout atual (branch ${job.branch}).`,
    "",
    "Dados do ticket:",
    JSON.stringify(ticket, null, 2),
    "",
    "Fluxo esperado:",
    "1. Inspecione o repositorio e os testes relevantes.",
    "2. Implemente a solucao e valide localmente.",
    "3. Se quiser abrir a PR explicitamente, chame open_pr com titulo/descricao; caso contrario, apenas responda ao final.",
    "4. Responda com um resumo conciso das mudancas e validacoes.",
  ].join("\n");
}

function entryText(entry) {
  const messages = Array.isArray(entry?.model) ? entry.model : [];
  const texts = [];
  for (const message of messages) {
    if (!message || message.role !== "assistant") continue;
    const content = message.content;
    if (typeof content === "string") {
      if (content.trim()) texts.push(content.trim());
      continue;
    }
    if (!Array.isArray(content)) continue;
    for (const block of content) {
      if (block && block.type === "text" && typeof block.text === "string") {
        const text = block.text.trim();
        if (text) texts.push(text);
      }
    }
  }
  return texts.join("\n").trim();
}

export function extractAnswerText(page, answerEntryId) {
  const items = Array.isArray(page?.items) ? page.items : [];
  if (answerEntryId !== undefined && answerEntryId !== null) {
    const exact = items.find((entry) => entry.id === answerEntryId);
    if (exact) {
      const text = entryText(exact);
      if (text) return text;
    }
  }
  for (const entry of items) {
    if (entry?.kind !== "pi.assistant") continue;
    const text = entryText(entry);
    if (text) return text;
  }
  return "";
}

export function truncateText(value, maxLength, suffix = "…") {
  const text = String(value ?? "");
  if (text.length <= maxLength) return text;
  if (maxLength <= suffix.length) return text.slice(0, maxLength);
  return `${text.slice(0, maxLength - suffix.length)}${suffix}`;
}
