//! Типы и помощники для процесса сервера: статус, буфер консоли, аргументы запуска.

pub mod job;

use std::collections::VecDeque;

use serde::Serialize;
use ts_rs::TS;

use crate::servers::ServerMeta;

/// Сколько строк консоли держим в памяти на сервер.
const CONSOLE_CAPACITY: usize = 5000;

#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[serde(tag = "state", rename_all = "camelCase")]
#[ts(export)]
pub enum ServerStatus {
    Stopped,
    Installing,
    Starting,
    Running,
    Stopping,
    /// Процесс завершился сам, без команды `stop`.
    Crashed { code: Option<i32> },
}

impl ServerStatus {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            ServerStatus::Starting | ServerStatus::Running | ServerStatus::Stopping
        )
    }
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum ConsoleStream {
    Stdout,
    Stderr,
    /// Команда, которую ввёл пользователь.
    Input,
    /// Сообщение от самого Hearth.
    System,
}

#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ConsoleLine {
    /// Сквозной номер строки: фронтенд по нему склеивает историю и живые события.
    #[ts(type = "number")]
    pub seq: u64,
    pub stream: ConsoleStream,
    pub text: String,
}

#[derive(Default, Debug)]
pub struct ConsoleBuffer {
    lines: VecDeque<ConsoleLine>,
    next_seq: u64,
}

impl ConsoleBuffer {
    pub fn push(&mut self, stream: ConsoleStream, text: String) -> ConsoleLine {
        let line = ConsoleLine {
            seq: self.next_seq,
            stream,
            text,
        };
        self.next_seq += 1;
        if self.lines.len() == CONSOLE_CAPACITY {
            self.lines.pop_front();
        }
        self.lines.push_back(line.clone());
        line
    }

    pub fn snapshot(&self) -> Vec<ConsoleLine> {
        self.lines.iter().cloned().collect()
    }

    /// Номер следующей строки: растёт, пока сервер что-то пишет.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Очищает строки, но не сбрасывает нумерацию.
    pub fn clear(&mut self) {
        self.lines.clear();
    }
}

/// Строка из stdout/stderr без перевода строки. Кодировку задаём флагами
/// `-Dstdout.encoding=UTF-8`, но на всякий случай декодируем с заменой.
pub fn decode_line(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Сервер дописал загрузку мира. Формат одинаковый у Vanilla, Paper и Fabric:
/// `Done (3.512s)! For help, type "help"`.
pub fn is_ready_line(line: &str) -> bool {
    line.contains("Done (") && line.contains("For help")
}

/// Подсказка по известным ошибкам в выводе сервера.
pub fn hint_for_line(line: &str) -> Option<&'static str> {
    if line.contains("FAILED TO BIND TO PORT") || line.contains("Failed to bind to port") {
        Some("Порт сервера занят другой программой или другим сервером. Измените порт в настройках.")
    } else if line.contains("Unrecognized VM option") || line.contains("Could not create the Java Virtual Machine") {
        Some("Java не приняла параметры запуска. Проверьте флаги JVM в настройках сервера.")
    } else if line.contains("UnsupportedClassVersionError") {
        Some("Ядру нужна более новая версия Java, чем установлена для этого сервера.")
    } else if line.contains("Could not reserve enough space") || line.contains("Cannot allocate memory") {
        Some("Не хватает оперативной памяти для выбранного объёма. Уменьшите память сервера.")
    } else {
        None
    }
}

/// Убирает цвета ANSI (`ESC[…m`): Paper красит лог.
pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            // Параметры и завершающая буква.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Само сообщение без заголовка лога. Заголовок разбирается слева направо, так
/// что текст из чата (`<Bob> ]: …`) за него не сойдёт. Форматы:
/// `[12:00:00 INFO]: …` (Paper), `[12:00:00] [Server thread/INFO]: …` (Vanilla),
/// `[…] […] [logger/]: …` (Forge, NeoForge), `[…] [… /INFO] (Minecraft) …` (Fabric).
pub fn log_message(line: &str) -> &str {
    let mut rest = line;
    while rest.starts_with('[') {
        let Some(end) = rest.find(']') else { return line };
        let after = &rest[end + 1..];
        if let Some(message) = after.strip_prefix(": ") {
            return message;
        }
        let Some(next) = after.strip_prefix(' ') else { return line };
        rest = next;
    }
    if rest.len() < line.len() && rest.starts_with('(') {
        if let Some(end) = rest.find(") ") {
            return &rest[end + 2..];
        }
    }
    rest
}

/// Аргументы `java` для запуска сервера. `java_major` — версия Java, на которой он пойдёт.
pub fn build_args(meta: &ServerMeta, jar: &str, java_major: u32) -> Vec<String> {
    let mut args = vec![
        format!("-Xms{}M", meta.memory_mb),
        format!("-Xmx{}M", meta.memory_mb),
    ];
    args.extend(meta.jvm_flags.iter().cloned());
    // Вывод в UTF-8, иначе кириллица в консоли превратится в кракозябры
    // (на русской Windows Java по умолчанию пишет в CP1251).
    args.extend(
        [
            "-Dfile.encoding=UTF-8",
            "-Dstdout.encoding=UTF-8",
            "-Dstderr.encoding=UTF-8",
            "-Dsun.stdout.encoding=UTF-8",
            "-Dsun.stderr.encoding=UTF-8",
        ]
        .map(String::from),
    );
    // Лог сборок мусора: по нему Hearth видит, сколько памяти миру реально
    // нужно (график на вкладке «Мониторинг»). Java 8 (Minecraft до 1.16.5)
    // такого флага не знает и с ним не запускается.
    if java_major >= 9 {
        args.push("-Xlog:gc:file=hearth-gc.log:uptime".into());
    }
    if meta.loader.is_paper_like() {
        // Цвета в консоли без настоящего терминала.
        args.push("-Dterminal.jline=false".into());
        args.push("-Dterminal.ansi=true".into());
    }
    // NeoForge и Forge запускаются через файл аргументов, который создал их установщик.
    if jar.ends_with(".txt") {
        args.push(format!("@{jar}"));
    } else {
        args.push("-jar".into());
        args.push(jar.into());
    }
    args.push("nogui".into());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_drops_oldest_but_keeps_numbering() {
        let mut b = ConsoleBuffer::default();
        for i in 0..(CONSOLE_CAPACITY + 10) {
            b.push(ConsoleStream::Stdout, i.to_string());
        }
        let snap = b.snapshot();
        assert_eq!(snap.len(), CONSOLE_CAPACITY);
        assert_eq!(snap[0].seq, 10);
        b.clear();
        assert_eq!(b.push(ConsoleStream::System, "x".into()).seq, (CONSOLE_CAPACITY + 10) as u64);
    }

    #[test]
    fn detects_ready_line() {
        assert!(is_ready_line(
            "[12:00:01] [Server thread/INFO]: Done (3.512s)! For help, type \"help\""
        ));
        assert!(!is_ready_line("[12:00:01] [Server thread/INFO]: Preparing spawn area: 50%"));
    }

    #[test]
    fn log_message_formats() {
        let cases = [
            ("[12:00:00 INFO]: Steve joined the game", "Steve joined the game"),
            ("[12:00:00] [Server thread/INFO]: Steve joined the game", "Steve joined the game"),
            ("[12дек.2026 19:50:30.580] [Server thread/INFO] [net.minecraft.server.MinecraftServer/]: Stopping server", "Stopping server"),
            ("[12:00:00] [Server thread/INFO] (Minecraft) Steve joined the game", "Steve joined the game"),
            ("[12:00:00] [Server thread/INFO]: <Bob> ]: Steve joined the game", "<Bob> ]: Steve joined the game"),
            ("[12:00:00] [Server thread/INFO] (Minecraft) <Bob> ]: x", "<Bob> ]: x"),
            ("Просто строка", "Просто строка"),
            ("[не закрыта", "[не закрыта"),
        ];
        for (line, want) in cases {
            assert_eq!(log_message(line), want, "{line}");
        }
        assert_eq!(strip_ansi("\u{1b}[38;5;3m[INFO]\u{1b}[m: Привет\u{1b}[0m"), "[INFO]: Привет");
    }

    #[test]
    fn decodes_crlf_lines() {
        assert_eq!(decode_line("Привет\r\n".as_bytes()), "Привет");
    }
}
