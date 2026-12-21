# CI de uma fase

1. Abra a PR como rascunho. Rode as suítes locais durante a implementação.
   O workflow de PR considera apenas a base `main`. Em rascunho os nove
   jobs ficam pulados, sem alocar runners. PRs encadeadas devem aguardar
   em rascunho até a fase anterior ser integrada e a base mudar para `main`.
2. Depois dos testes locais e da revisão independente, marque a PR como
   pronta para revisão. Isso dispara a suíte completa. Cada novo push
   nessa PR pronta cancela a execução anterior e testa o novo commit.
   Voltar a rascunho cancela a execução em curso. Para testar uma nova
   base sem novo commit, volte a rascunho e marque a PR como pronta.
3. Antes do merge, em uma cópia confiável e com `gh` autenticado para
   leitura de PRs e Actions, execute `node e2e/verify-pr-ci.mjs NUMERO`.
   Exija saída zero e use o SHA impresso como condição do merge
   (`--match-head-commit` no GitHub CLI). Confira também a revisão
   independente no mesmo commit. Interrompa em caso de falha, falta de
   franquia ou mudança da base. Uma execução pulada não aprova a entrega.
4. Após o merge, a suíte roda em `main`. Esses pushes não cancelam
   outros testes. Atualize a base da próxima PR antes de excluir a branch
   anterior e confirme que a nova base foi incorporada.

O verificador consulta os nove jobs e compara o SHA do checkout de teste
com o merge atual do GitHub. Ele não faz merge nem concede permissões.
É uma verificação do operador; outros clientes e a interface do GitHub
dependem das regras de proteção configuradas no servidor.

## GitHub Actions

O destino usa exclusivamente `ubuntu-24.04` hospedado pelo GitHub. Os nove
jobs de `infra-ci` e o check `security` rodam em PRs prontas para `main` e
nos pushes à `main`. A auditoria de segurança também roda semanalmente.
Nenhum runner local, registro na API ou token de administração é necessário.
O verificador local confere os nove jobs funcionais; confira também `security`
e a aprovação independente nas regras de `main`.

Para abrir um rascunho a partir de uma branch publicada, use
`node e2e/open-draft.mjs ruanzerah/agentic-heaven feat/exemplo "Título"`.
Preencha o template antes de liberar a revisão. Veja [publicação](publicacao.md).

## Parecer técnico

O operador solicita a revisão independente do diff entre a base e a ponta
da PR. O GitHub Actions executa os checks; a revisão por agente é iniciada
separadamente. Registre os dois SHAs e indique quais testes foram executados,
com links para a execução correspondente. Separe evidências históricas de
resultados obtidos na versão revisada.

Para cada problema, comente na linha alterada ou inclua um link permanente
para `arquivo:linha` no SHA revisado. Descreva:

- a entrada ou sequência de eventos que dispara o problema;
- o comportamento observado no código, o resultado esperado e o impacto;
- a gravidade, se bloqueia o merge e por quê;
- a correção proposta e um teste que falharia antes dela.

Identifique hipóteses e limitações da análise. Se não houver achados, registre
os comportamentos verificados e as lacunas de cobertura. Evite recomendações
baseadas apenas em nomes de arquivos ou títulos da descrição.

Use `REQUEST_CHANGES` para falhas bloqueantes, `COMMENT` quando faltar evidência
para decidir e `APPROVE` somente com parecer favorável e checks confirmados.
Se a base ou a ponta mudar, revalide o diff antes de publicar pelo GitHub App.

## Revisão do Dependabot

O GitHub verifica versões às segundas (08h–10h de São Paulo) e trata alertas
de segurança separadamente. O workflow **Revisão de dependências** roda na
`main` a cada três horas ou via **Actions → Run workflow**, sem OpenCode.
Processa no máximo uma PR elegível por execução. O provedor pode cobrar por
chamada. Desative o workflow para interromper novas chamadas.

Em **Settings → Environments → dependency-review**, limite o ambiente à branch
`main` com deployment branch policy e cadastre como **Environment secrets**:

| Nome | Conteúdo |
| --- | --- |
| `REVIEW_BASE_URL` | URL HTTPS acessível pelo runner, incluindo o prefixo da API, por exemplo `https://api.example.org/v1`. O cliente acrescenta `/chat/completions`. |
| `REVIEW_API_KEY` | Chave exclusiva do modelo, com limite de gastos. |
| `REVIEW_MODEL` | ID do modelo no provedor compatível com OpenAI Chat Completions. |
| `REVIEW_APP_CLIENT_ID` | Client ID do `app-exodus-bot`. |
| `REVIEW_APP_PRIVATE_KEY` | Chave PEM do App. Revogue e substitua em caso de exposição. |

Não cadastre esses valores como secrets de repositório: secrets de repositório
ficam disponíveis a todos os jobs. O ambiente não deve exigir aprovadores
manuais, pois o workflow roda no agendamento; basta a restrição de branch.

A análise roda no job `prepare` com o ambiente `dependency-review`, sem o secret
do App no passo que chama o modelo e sem credencial de escrita. Apenas os três
secrets do modelo são mapeados no passo de análise, e somente o diff público é
enviado ao provedor. O job de publicação roda em outro runner, no mesmo
ambiente, e não recebe os secrets do modelo no passo de publicação: mapeia
apenas as credenciais do App. Ele baixa o parecer, refaz a leitura da PR e do
diff, confere o digest, revalida o formato e só então publica pelo App. Um
parecer adulterado ou preso a outro SHA é recusado.

Como os dois jobs usam o mesmo ambiente, alterações no workflow podem mudar o
mapeamento de secrets. Por isso qualquer mudança em `.github/workflows/` exige
revisão manual e o App não recebe escrita em workflows.

Não salve valores no Git, na descrição de PRs ou em logs. A chave do App
permite criar tokens para suas instalações: revise com atenção qualquer
workflow com acesso ao ambiente.

A revisão exige PR do Dependabot na origem, commits com autor `dependabot[bot]`
e verificação válida (o GitHub pode usar `web-flow` como committer), dez checks
verdes, base atual e que a CI e a auditoria tenham sido disparadas pelo próprio
Dependabot (`triggering_actor`). A auditoria precisa comprovar o checkout do
merge de teste atual. Antes de aprovar, o workflow consulta a decisão agregada
e as discussões: com alterações solicitadas ou discussão pendente, um APPROVE
vira COMMENT. Após publicar e revalidar tudo, ele integra imediatamente com o
SHA conferido; não agenda merge para depois. Se a proteção exigir aprovação
extra para a alteração, o merge é recusado e a PR fica para o proprietário.
Um parecer já publicado para o mesmo SHA evita nova chamada ao modelo: se for
APPROVE, o workflow apenas revalida e tenta integrar novamente; se for COMMENT
ou REQUEST_CHANGES, aguarda um novo commit ou intervenção manual. Nenhum
resultado de IA substitui as proteções do GitHub.

Use revisão manual para diffs grandes (mais de 60 mil caracteres serializados),
incompletos, arquivos novos ou fora da lista permitida e qualquer mudança em
`.github/workflows/`. Atualizações do Dependabot para Actions exigem revisão e
integração pelo proprietário; o token usado neste workflow não recebe escrita
em workflows. Se o provedor falhar, confira os secrets do ambiente
`dependency-review` e o suporte a `finish_reason: stop` e rode novamente.
