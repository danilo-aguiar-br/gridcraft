# Formula language

View → Interface language sets the language for formula entry and display. On first run the
preference follows the system language. **Español**, **Polski** and **Português (Brasil)**
have localized formulas. Other interfaces use the English table and separators.

## Brazilian Portuguese

`=SOMA(1;2,5)` is stored as `=SUM(1,2.5)` and shown again as `=SOMA(1;2,5)`. Arguments use
semicolons, decimals use commas and array columns use backslashes. Names such as `MÉDIA`,
`SE` and `PROCV` are case-insensitive. Functions without a translated name retain the English
name. Table specifiers are `[#Tudo]`, `[#Dados]`, `[#Cabeçalhos]`, `[#Totais]` and `[#Esta linha]`,
with a semicolon between parts as in `Tabela1[[#Cabeçalhos];[Qtd]]`.

Typing `VERDADEIRO`, `FALSO` or a Portuguese error value (`#N/D`, `#VALOR!`, `#NOME?`, `#NÚM!`,
`#NULO!`, `#DESPEJAR!`) in a General cell enters the logical or error value; other errors keep
their English spelling. The grid and formula bar show the same names. A text-formatted cell keeps
text.

If the cell has a list validation with an entry spelled like one of these values, typing that
entry enters it as text, with or without a dropdown or error alert.

Ctrl+' starts an edit with the formula of the cell above in the interface's formula language,
references unchanged. Text above that spells one of these values is copied with a leading
apostrophe, except into a text-formatted cell, so it stays text.

## Spanish

| Spanish | Canonical English |
| --- | --- |
| `SUMA` | `SUM` |
| `PROMEDIO` | `AVERAGE` |
| `SI` | `IF` |
| `CONTAR` | `COUNT` |
| `SUMAR.SI` | `SUMIF` |
| `CONTAR.SI` | `COUNTIF` |
| `BUSCARV` | `VLOOKUP` |
| `HOY` | `TODAY` |
| `VERDADERO`, `FALSO` | `TRUE`, `FALSE` (literals or function calls) |

Names are case-insensitive. Spanish formulas use decimal commas (`1,5`), semicolon arguments
and reference unions, and backslashes between array columns (`{1\2;3\4}`). For example,
`=SI(VERDADERO;SUMA(1,5;2,25);0)` evaluates to 3.75. English mode retains comma arguments,
decimal points and comma array columns; it does not silently translate Spanish aliases.

## Polish

**Polish** (`FormulaLocale::Pl`, selected by the Polish interface language) follows Polish Excel:
434 Polish function names (`SUMA`, `JEŻELI`, `WYSZUKAJ.PIONOWO`, `X.WYSZUKAJ`…; the other
functions keep their English names there too, e.g. `MAX`, `COS`, `LET`), `PRAWDA`/`FAŁSZ`, the
same separators as Spanish, Polish error values (`#DZIEL/0!`, `#N/D`, `#ARG!`, `#ROZLANIE!`…) and
table specifiers with `;` between parts (`Tabela1[[#Nagłówki];[Kwota]]`). English names and
error values typed in Polish mode are accepted. Cell values (`TRUE`, `#DIV/0!` in the grid) are
still shown in English, as in Spanish.

## Editor and storage

The cell editor, formula bar, Show Formulas, autocomplete, the Formula ribbon, Insert Function, and argument hints
use the selected formula language. Common Spanish function help is translated; functions
without a Spanish entry retain their English names/help. General interface labels and errors
fall back to English where Spanish translations are not provided. An edit captures its language
when it starts so switching the preference cannot reinterpret unfinished input.

Workbook/sheet names, table names, LET bindings and LAMBDA parameters take precedence over
aliases. Text, sheet names and table column names are unchanged. When a localized spelling
would collide with a name, displayed formulas retain the canonical spelling to preserve meaning.

Stored formulas, XLSX import/export, engine commands, control/API calls, CLI evaluation and
clipboard exchange retain strict English syntax. This also applies to advanced dialogs such as
Name Manager and conditional-format rules. Localization happens at the cell/formula-bar editor
boundary, including filling the selected range with Ctrl+Enter; it does not change the workbook
format or teach the calculation engine ambiguous aliases. With Ctrl+Enter each cell of the
selection follows its own format: text-formatted cells keep the entry as typed, and the others
get the formula or value it stands for, whichever cell is active.
