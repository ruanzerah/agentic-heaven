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

## Executor local

Em repositório privado, os nove jobs usam `exodus-kvm` em PRs internas
e na `main`. O controlador local solicita o código de registro pela API
com um GitHub App autorizado (`Administration: write`). Um erro de emissão
pausa a fila. Não cole tokens em logs, PRs ou chats.
O controlador local inicia uma VM Ubuntu 24.04 descartável para cada job;
dentro dela, um runner oficial efêmero é cadastrado com nome único,
executa um único job e a VM é destruída. A VM tem Docker próprio e requer
AppArmor, cgroups v2 e acesso HTTPS. O controlador consulta a fila
enquanto a sessão do computador estiver ativa; os jobs aguardam quando
não há runner online. O código temporário de cadastro fica em cache
volátil (tmpfs) por até 50 minutos; numa VM, ele é copiado para um disco
descartável, apagado na própria VM antes do job e removido do host ao
fim da execução. O job nunca recebe acesso ao código. Nunca envie esse
código em PRs. Falhas repetidas, inclusive VM morta antes de concluir o
job, pausam o controlador para evitar laços.

O controlador recusa iniciar se houver forks, mais de um colaborador ou
algum job solicitando a etiqueta fora do workflow confiável, para que
código não autorizado não dispute a VM. Mantenha o repositório privado
com o dono como único colaborador; desativar **Allow forking** é
recomendado.

Repositórios públicos e PRs de forks usam `ubuntu-24.04` hospedado pelo
GitHub. O workflow público `security` é um décimo check independente
do verificador dos nove jobs. Veja [publicação](publicacao.md).
Para voltar a
esse executor também nas PRs internas e na `main`, defina a variável
de repositório `EXODUS_HOSTED_CI=true` antes da execução. Esse caminho
usa a franquia do GitHub. A etiqueta serve para roteamento: restrinja
o cadastro ao repositório privado e revise mudanças de workflows.
