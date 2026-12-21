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
