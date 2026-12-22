# Mejoras pendientes

## Responder desde el conector MCP a una sesión que espera en pantalla

*Anotada el 22-dic-2026, a petición de David. Hecha el mismo día (`get_session` enseña la
pregunta y `answer_prompt` la contesta). Falta la respuesta con texto libre.*

Ahora, cuando una sesión espera una respuesta en su pantalla (un aviso de permisos, una
pregunta con opciones o la confianza en una carpeta), el conector MCP solo dice que está
`waiting` («busy: waiting for your answer»). No enseña qué pregunta ni qué opciones da, y
no hay forma de contestarla. Además, `send_message` se niega a escribir en ella, y hace bien.
Para contestar hay que estar delante de la pantalla o tener el Remote Control abierto en esa
sesión.

Propuesta:

- `get_session` (y `list_sessions` en las que esperen) devuelve la pregunta tal como está en
  pantalla: el título (p. ej. «Bash command»), el comando o texto que se pide aprobar, las
  advertencias y la lista numerada de opciones, con la marcada por defecto.
- Herramienta nueva `answer_prompt(name, option)`, que elige una de esas opciones por su
  número. Antes de pulsar comprueba que la pantalla sigue mostrando la misma pregunta. Para
  eso usa una huella de la pregunta que devolvió `get_session` y que se pasa de vuelta, y así
  no contesta a otra que haya salido entretanto. Después comprueba en qué estado queda la
  sesión.
- Opción de escribir texto libre cuando la pregunta lo admite («tab to amend», «Other»).
- Debe quedar claro en la descripción de la herramienta que solo se usa cuando el usuario
  lo pide expresamente para esa pregunta. Un aviso de permisos no se aprueba por iniciativa
  propia.

Caso que lo motivó: «Emaús - App» (radbodo) se quedó esperando la aprobación de un
`git commit` + `git push` (la regla `Bash(git push:*)` de los ajustes del proyecto se
impone al modo automático) mientras David no estaba delante.
