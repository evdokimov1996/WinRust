# What this fork changes / Что изменено в этом форке

This is [WinRust](https://github.com/HuhDept/WinRust) by Lemxy and contributors (MIT or Apache-2.0) with a few fixes for the taskbar on two monitors with different scaling. It is not an official build. The changes were written with the help of Claude Code.

Это [WinRust](https://github.com/HuhDept/WinRust) автора Lemxy и участников проекта (лицензии MIT или Apache-2.0) с исправлениями панели задач для двух мониторов с разным масштабом. Это не официальная сборка. Правки сделаны с помощью Claude Code.

| Branch / Ветка | English | По-русски |
|---|---|---|
| `fix/topbar-larger-than-monitor` | The bar no longer hides when a large window is dragged to a monitor with a higher scale | Панель не пропадает, когда большое окно перетаскивают на монитор с большим масштабом |
| `fix/topbar-parked-window` | A minimized window no longer jumps to the other monitor or hides its bar | Свёрнутое окно не перескакивает на другой монитор и не прячет там панель |
| `fix/topbar-work-area-retry` | Windows no longer stay under the bar for up to a minute | Окна не остаются под панелью до минуты |
| `feat/own-animations-switch` | `%ProgramData%\WinRust\no-animations.txt` with `1` in it turns off WinRust's animations only, not those of Windows and web pages | Файл `%ProgramData%\WinRust\no-animations.txt` с цифрой `1` выключает анимации только у WinRust, не трогая Windows и сайты |

- **`fixes`** (this branch): all four on top of the 0.9.0 code. Automated tests pass; it has not been used on a real desktop yet. / все четыре правки поверх кода 0.9.0. Автоматические тесты пройдены, на рабочем компьютере ещё не проверялась.
- **`panel-smooth`**: the 0.8.8 version in daily use, which also draws the bar's text faster. / версия на основе 0.8.8, которой пользуются каждый день; в ней ещё и быстрее рисуется текст панели.

There are no ready-made programs here, only the source: see [build instructions](CONTRIBUTING.md#development-setup). / Готовых программ здесь нет, только исходный код: [как собрать](CONTRIBUTING.md#development-setup).
