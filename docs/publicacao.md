# Avaliação de publicação — 21/12/2026

**Decisão recomendada: manter a origem privada.** Preparar `agentic-heaven`
como repositório separado, com uma cópia revisada dos fontes e atribuições.
Isso preserva as PRs em andamento e evita expor a discussão privada, branches
de backup, históricos de execução e artefatos. Antes da cópia, confirmar
titularidade, preservar créditos e revisar referências ao produto, prompts,
URLs, exemplos e dados dos autores. MIT é a proposta para o código próprio.
Dependências e binários mantêm suas licenças. Conferir avisos e obrigações
de redistribuição antes de publicar imagens ou empacotar Pi-Bolt.

## Evidências e limites

- Base `9dfbb9a`. Gitleaks 8.30.1, 142 commits alcançáveis nas referências
  locais, mensagens e 706 blobs únicos. Cinco ocorrências em versões de
  dois testes: chave sintética de `github.rs` e identificador de repetição
  de `phase_a.rs`. Testes agora geram a chave em memória com `openssl`
  e usam um identificador distinto. Nenhuma credencial operacional confirmada.
  Repetir `gitleaks git --log-opts="--all --full-history" --redact=100 .`
  e `gitleaks dir --redact=100 .` antes da publicação. A primeira varredura
  ainda aponta as versões antigas. Conferir cada alerta.
- `npm audit` nos lockfiles de worker e validator: zero avisos. RustSec:
  `RUSTSEC-2026-0459` corrigido com `libsqlite3-sys` 0.39.1 via `rusqlite`
  0.41.1. `chrono` 0.4.46 em native está sem manutenção
  (`RUSTSEC-2026-0543`); sem atualização corretiva indicada. Avaliar migração
  e compatibilidade das datas persistidas até 21/01/2027 ou antes do lançamento.
- Revisão dirigida a configuração, CI, fronteiras de autorização e isolamento.
  Ficam pendentes revisão linha a linha, dependências de sistema das imagens,
  binários externos, logs, caches, issues, PRs, releases, referências remotas
  ausentes deste clone e configurações da conta. Uma varredura limpa não
  certifica ausência de segredos ou falhas.

## Antes de abrir

1. Usar uma instalação do GitHub App limitada ao projeto. Separar a identidade
   autora do revisor e da administração. Não copiar chaves para o novo repo.
   Desvincular runners próprios e desativar o controlador local antes de
   qualquer troca de visibilidade da origem. A etiqueta de um runner não
   controla acesso. Revisar integrações, webhooks, variáveis e segredos.
2. Isolar projetos por implantação. Hoje o orquestrador registra `project_id`,
   mas o cache de fontes é compartilhado e os agentes têm configuração por
   projeto. Para compartilhar uma instalação, exigir isolamento comprovado de
   checkouts, volumes, artefatos, sessões Durable, banco, orçamento e MCP;
   testar que o projeto B não lê ou altera dados de A, inclusive após recuperação.
   Extrair as validações do jogo e os prompts para um perfil opcional.
3. Habilitar relatórios privados de vulnerabilidades, secret scanning e push
   protection. Em Actions, exigir aprovação de contribuições externas e manter
   o token padrão somente leitura. GitHub oferece tempo gratuito nos runners
   padrão de repositórios públicos; armazenamento e runners maiores têm
   políticas próprias. Não expor o serviço à Internet para abrir o código.
4. Com os workflows na `main` pública, validar uma PR de teste, inclusive de
   fork. Conferir os dez checks. Importar `.github/main.ruleset.json` em
   **Settings → Rules → Rulesets** no destino, verificando as regras existentes.
   O arquivo sozinho não ativa proteção. Confirmar bloqueio de push direto,
   exclusão, force push, revisão desatualizada e merge com CI incompleta.
   Habilitar **Allow auto-merge** somente depois de testar os bloqueios.
5. Para uma branch já publicada no destino, execute de uma cópia confiável
   `node e2e/open-draft.mjs dono/agentic-heaven feat/exemplo "Título da PR"`.
   Com `gh` autenticado, ele retorna a PR aberta ou cria um rascunho com o
   template da `main`. Preencha a descrição. Depois de `gh pr ready`, a triagem comenta escopo,
   lacunas e áreas de risco. Ela não analisa o conteúdo do diff. Um revisor
   independente com permissão de escrita deve conferir o diff e os testes,
   aprovar o último push e resolver discussões. Com bot autor, o dono pode
   revisar. Se o dono também for o único revisor e autor, a regra bloqueará
   o merge. Para enfileirar o merge condicionado às regras, use
   `gh pr merge NUMERO --auto --squash --match-head-commit SHA_REVISADO`.

Referências: [cobrança de Actions](https://docs.github.com/en/billing/concepts/product-billing/github-actions),
[rulesets](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/about-rulesets),
[segurança de Actions](https://docs.github.com/en/actions/reference/security/secure-use).
