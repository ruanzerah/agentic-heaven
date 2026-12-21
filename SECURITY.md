# Segurança

Para relatar um problema, use **Security → Report a vulnerability** quando
disponível ou contate o mantenedor em privado. Não publique credenciais,
logs brutos, dados de tickets ou reproduções com dados reais em issues.
Informe versão, componente, impacto e como confirmar a correção em um
ambiente isolado. Revogue imediatamente credenciais expostas.

Este software pressupõe um operador confiável. Mantenha MCP, OpenBot e
model-proxy em redes privadas. Use tokens distintos por função, projeto e
ambiente. O processo do agente executa código do projeto e recebe acesso
ao banco de desenvolvimento. Use dados descartáveis. Não entregue acesso
ao host, chaves do GitHub App ou segredos de produção ao agente.

Para projetos de proprietários diferentes, use instalações, credenciais,
redes, volumes e caches separados. O Compose atual compartilha o cache de
fontes entre processos. A montagem somente leitura ainda permite leitura.
Não use a pilha como serviço público para múltiplos clientes.

Contribuições externas devem executar apenas em runners hospedados
descartáveis, sem segredos. Mantenha a credencial de publicação de pareceres
fora do ambiente que analisa o diff ou executa código da PR. Antes de publicar,
confirme a base e a ponta revisadas e vincule o parecer ao SHA com `commit_id`.
