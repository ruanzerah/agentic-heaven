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

A triagem usa os metadados da PR e publica um comentário sem baixar código.
Para abrir um rascunho a partir de uma branch publicada, use
`node e2e/open-draft.mjs ruanzerah/agentic-heaven feat/exemplo "Título"`.
Preencha o template antes de liberar a revisão. Veja [publicação](publicacao.md).
