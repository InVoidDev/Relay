//! What the editor proposes for C without looking at any file: keywords,
//! directives, and the functions and headers of the standard library and POSIX.
//! Nothing of it is read from the computer, so it is the same for files of servers.

use std::collections::HashMap;
use std::sync::LazyLock;

/// A name that is known without having been typed before.
#[derive(Debug, PartialEq)]
pub struct Known {
    pub name: &'static str,
    /// The header that declares it, or what it is.
    pub note: &'static str,
    /// What is inserted in place of the name, written like a snippet.
    pub body: Option<String>,
}

/// Headers of C use the same names in the languages built on it. Files ending
/// in `.h` are taken for Objective-C.
pub fn is_c(syntax: &str) -> bool { matches!(syntax, "C" | "C++" | "Objective-C" | "Objective-C++") }

pub const DIRECTIVES: [&str; 12] = ["include", "define", "ifdef", "ifndef", "if", "elif", "else", "endif", "undef", "pragma", "error", "line"];

/// Where the name of a header begins when the caret follows `line`, in
/// characters, and whether it is one of the project (`"`) and not of the system.
pub fn include(line: &str) -> Option<(usize, bool)> {
    let rest = line.trim_start().strip_prefix('#')?.trim_start().strip_prefix("include")?.trim_start();
    let own = rest.starts_with('"');
    let name = rest.strip_prefix(['<', '"'])?;
    (!name.contains(['>', '"'])).then(|| (line.chars().count() - name.chars().count(), own))
}

/// Where the name of a directive begins when the caret follows `line`.
pub fn directive(line: &str) -> Option<usize> {
    let name = line.trim_start().strip_prefix('#')?.trim_start();
    name.chars().all(|c| c.is_ascii_alphabetic()).then(|| line.chars().count() - name.chars().count())
}

/// Whether the end of `text` is code, and not in a comment or between quotes.
pub fn in_code(text: &str) -> bool {
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '/' if it.peek() == Some(&'/') => if !it.by_ref().any(|c| c == '\n') { return false; },
            '/' if it.peek() == Some(&'*') => {
                it.next();
                let mut star = false;
                if !it.by_ref().any(|c| { let end = star && c == '/'; star = c == '*'; end }) { return false; }
            }
            '"' | '\'' => loop {
                match it.next() {
                    None => return false,
                    Some('\\') => { it.next(); }
                    // Neither goes on in the next line.
                    Some(x) if x == c || x == '\n' => break,
                    _ => {}
                }
            },
            _ => {}
        }
    }
    true
}

/// `f(a, "b", ...)` as a snippet: a stop for each argument, and one behind it all.
fn call(name: &str, args: &str) -> String {
    let mut s = format!("{name}(");
    for (i, a) in args.split(", ").filter(|a| !a.is_empty()).enumerate() {
        let n = i + 1;
        if a == "..." { s += &format!("${n}"); continue; }
        if i > 0 { s += ", "; }
        s += &match a.strip_prefix('"').and_then(|a| a.strip_suffix('"')) {
            Some("") => format!("\"${n}\""),
            Some(text) => format!("\"${{{n}:{text}}}\""),
            None => format!("${{{n}:{a}}}"),
        };
    }
    s + ")$0"
}

/// Everything known, the more usual first.
pub static KNOWN: LazyLock<Vec<Known>> = LazyLock::new(|| {
    let mut v = vec![Known { name: "main", note: "snippet", body: Some("int main(${1:void}) {\n\t$0\n\treturn 0;\n}".into()) }];
    v.extend(KEYWORDS.split_whitespace().map(|name| Known { name, note: "", body: None }));
    for l in LIBRARY.lines().filter(|l| !l.is_empty()) {
        let (note, names) = l.split_once(": ").unwrap();
        v.extend(names.split("; ").map(|n| match n.split_once('(') {
            Some((name, args)) => Known { name, note, body: Some(call(name, args.strip_suffix(')').unwrap())) },
            None => Known { name: n, note, body: None },
        }));
    }
    v
});
static BY_NAME: LazyLock<HashMap<&str, &Known>> = LazyLock::new(|| KNOWN.iter().map(|k| (k.name, k)).collect());
pub fn known(name: &str) -> Option<&'static Known> { BY_NAME.get(name).copied() }

const KEYWORDS: &str = "int char void return if else for while do switch case break continue default struct enum union typedef \
    const static extern unsigned signed long short float double sizeof goto inline register restrict volatile auto";

pub const HEADERS: &[&str] = &[
    "stdio.h", "stdlib.h", "string.h", "stdint.h", "stdbool.h", "stddef.h", "math.h", "ctype.h", "time.h", "errno.h", "limits.h", "float.h",
    "assert.h", "stdarg.h", "signal.h", "setjmp.h", "locale.h", "inttypes.h", "complex.h", "fenv.h", "iso646.h", "stdalign.h", "stdatomic.h",
    "stdnoreturn.h", "tgmath.h", "threads.h", "uchar.h", "wchar.h", "wctype.h",
    "unistd.h", "fcntl.h", "pthread.h", "semaphore.h", "dirent.h", "strings.h", "getopt.h", "poll.h", "dlfcn.h", "glob.h", "fnmatch.h", "regex.h",
    "pwd.h", "grp.h", "netdb.h", "termios.h", "syslog.h", "spawn.h", "sched.h", "libgen.h", "langinfo.h", "iconv.h", "utime.h", "mqueue.h",
    "arpa/inet.h", "netinet/in.h", "netinet/tcp.h", "net/if.h",
    "sys/types.h", "sys/stat.h", "sys/wait.h", "sys/time.h", "sys/socket.h", "sys/mman.h", "sys/ioctl.h", "sys/select.h", "sys/resource.h",
    "sys/uio.h", "sys/un.h", "sys/utsname.h", "sys/times.h", "sys/statvfs.h", "sys/file.h", "sys/param.h", "sys/epoll.h",
    "sys/ipc.h", "sys/shm.h", "sys/sem.h", "sys/msg.h", "windows.h",
];

/// A header in each line, and what it declares. An argument in quotes is a
/// string that is nearly always written there.
const LIBRARY: &str = r#"
stdio.h: printf("", ...); scanf("", ...); fprintf(stream, "", ...); sprintf(str, "", ...); snprintf(str, size, "", ...); fscanf(stream, "", ...); sscanf(str, "", ...); puts(str); putchar(c); getchar(); fopen(path, "r"); fclose(stream); fgets(str, size, stream); fputs(str, stream); fgetc(stream); fputc(c, stream); getc(stream); putc(c, stream); ungetc(c, stream); fread(ptr, size, count, stream); fwrite(ptr, size, count, stream); fseek(stream, offset, whence); ftell(stream); rewind(stream); fflush(stream); feof(stream); ferror(stream); clearerr(stream); perror(str); remove(path); rename(from, to); freopen(path, "r", stream); setbuf(stream, buf); setvbuf(stream, buf, mode, size); tmpfile(); vprintf(format, args); vfprintf(stream, format, args); vsprintf(str, format, args); vsnprintf(str, size, format, args); vscanf(format, args); vfscanf(stream, format, args); vsscanf(str, format, args); fgetpos(stream, pos); fsetpos(stream, pos); getline(line, size, stream); popen(command, "r"); pclose(stream); fdopen(fd, "r"); fileno(stream); dprintf(fd, "", ...); FILE; stdin; stdout; stderr; EOF; SEEK_SET; SEEK_CUR; SEEK_END; BUFSIZ; fpos_t; _IOFBF; _IOLBF; _IONBF
stdlib.h: malloc(size); calloc(count, size); realloc(ptr, size); free(ptr); exit(status); abort(); atexit(function); _Exit(status); atoi(str); atol(str); atoll(str); atof(str); strtol(str, end, base); strtoll(str, end, base); strtoul(str, end, base); strtoull(str, end, base); strtod(str, end); strtof(str, end); strtold(str, end); rand(); srand(seed); qsort(base, count, size, compare); bsearch(key, base, count, size, compare); abs(n); labs(n); llabs(n); div(a, b); ldiv(a, b); lldiv(a, b); getenv(name); setenv(name, value, overwrite); unsetenv(name); system(command); aligned_alloc(alignment, size); mkstemp(template); mkdtemp(template); realpath(path, resolved); mbstowcs(dest, src, n); wcstombs(dest, src, n); EXIT_SUCCESS; EXIT_FAILURE; RAND_MAX; div_t; ldiv_t
string.h: strlen(str); strcmp(a, b); strncmp(a, b, n); strcpy(dest, src); strncpy(dest, src, n); strcat(dest, src); strncat(dest, src, n); strchr(str, c); strrchr(str, c); strstr(str, sub); strtok(str, delim); strtok_r(str, delim, save); strdup(str); strndup(str, n); strnlen(str, n); strspn(str, accept); strcspn(str, reject); strpbrk(str, accept); strerror(errnum); strerror_r(errnum, buf, size); strcoll(a, b); strxfrm(dest, src, n); strsignal(sig); memcpy(dest, src, n); memmove(dest, src, n); memset(ptr, value, n); memcmp(a, b, n); memchr(ptr, value, n)
strings.h: strcasecmp(a, b); strncasecmp(a, b, n)
stddef.h: NULL; size_t; ptrdiff_t; wchar_t; max_align_t; offsetof(type, member)
stdint.h: int8_t; int16_t; int32_t; int64_t; uint8_t; uint16_t; uint32_t; uint64_t; intptr_t; uintptr_t; intmax_t; uintmax_t; int_fast8_t; int_fast16_t; int_fast32_t; int_fast64_t; uint_fast8_t; uint_fast16_t; uint_fast32_t; uint_fast64_t; int_least8_t; int_least16_t; int_least32_t; int_least64_t; uint_least8_t; uint_least16_t; uint_least32_t; uint_least64_t; INT8_MIN; INT8_MAX; INT16_MIN; INT16_MAX; INT32_MIN; INT32_MAX; INT64_MIN; INT64_MAX; UINT8_MAX; UINT16_MAX; UINT32_MAX; UINT64_MAX; SIZE_MAX; INTPTR_MAX; UINTPTR_MAX; INTMAX_MAX; UINTMAX_MAX
stdbool.h: bool; true; false
limits.h: INT_MAX; INT_MIN; UINT_MAX; LONG_MAX; LONG_MIN; ULONG_MAX; LLONG_MAX; LLONG_MIN; ULLONG_MAX; SHRT_MAX; SHRT_MIN; USHRT_MAX; CHAR_MAX; CHAR_MIN; SCHAR_MAX; SCHAR_MIN; UCHAR_MAX; CHAR_BIT; PATH_MAX
float.h: FLT_MAX; FLT_MIN; FLT_EPSILON; DBL_MAX; DBL_MIN; DBL_EPSILON; LDBL_MAX; LDBL_MIN; LDBL_EPSILON
math.h: sqrt(x); pow(x, y); fabs(x); floor(x); ceil(x); round(x); trunc(x); fmod(x, y); sin(x); cos(x); tan(x); asin(x); acos(x); atan(x); atan2(y, x); sinh(x); cosh(x); tanh(x); asinh(x); acosh(x); atanh(x); exp(x); exp2(x); expm1(x); log(x); log2(x); log10(x); log1p(x); cbrt(x); hypot(x, y); fmin(x, y); fmax(x, y); fdim(x, y); fma(x, y, z); lround(x); llround(x); lrint(x); rint(x); nearbyint(x); remainder(x, y); copysign(x, y); nextafter(x, y); frexp(x, exp); ldexp(x, exp); modf(x, whole); erf(x); erfc(x); tgamma(x); lgamma(x); sqrtf(x); powf(x, y); fabsf(x); floorf(x); ceilf(x); roundf(x); fmodf(x, y); sinf(x); cosf(x); tanf(x); atan2f(y, x); expf(x); logf(x); isnan(x); isinf(x); isfinite(x); signbit(x); NAN; INFINITY; HUGE_VAL; M_PI; M_E
ctype.h: isalpha(c); isdigit(c); isalnum(c); isspace(c); isupper(c); islower(c); ispunct(c); isprint(c); isgraph(c); iscntrl(c); isxdigit(c); isblank(c); toupper(c); tolower(c)
time.h: time(timer); clock(); difftime(end, start); mktime(tm); localtime(timer); gmtime(timer); localtime_r(timer, result); gmtime_r(timer, result); strftime(str, size, "%Y-%m-%d", tm); asctime(tm); ctime(timer); clock_gettime(clock, ts); nanosleep(request, remaining); time_t; clock_t; CLOCKS_PER_SEC; CLOCK_MONOTONIC; CLOCK_REALTIME
errno.h: errno; EINTR; EAGAIN; EINVAL; ENOENT; EACCES; EEXIST; ENOMEM; EPERM; EIO; EBADF; EPIPE; ERANGE; EDOM; EBUSY; ENOTDIR; EISDIR; ENOSPC; EWOULDBLOCK; ETIMEDOUT; ECONNREFUSED; ECONNRESET; EINPROGRESS; EADDRINUSE
assert.h: assert(expression); static_assert(expression, "")
stdarg.h: va_list; va_start(args, last); va_arg(args, type); va_end(args); va_copy(dest, src)
signal.h: signal(sig, handler); raise(sig); kill(pid, sig); sigaction(sig, action, old); sigemptyset(set); sigfillset(set); sigaddset(set, sig); sigdelset(set, sig); sigismember(set, sig); sigprocmask(how, set, old); sigset_t; sig_atomic_t; SIGINT; SIGTERM; SIGKILL; SIGSEGV; SIGABRT; SIGFPE; SIGILL; SIGHUP; SIGPIPE; SIGALRM; SIGCHLD; SIGUSR1; SIGUSR2; SIGSTOP; SIGCONT; SIG_DFL; SIG_IGN; SIG_ERR
setjmp.h: setjmp(env); longjmp(env, value); jmp_buf
locale.h: setlocale(category, ""); localeconv(); LC_ALL; LC_NUMERIC; LC_TIME
inttypes.h: PRId64; PRIu64; PRIx64; PRId32; PRIu32; PRIx32; SCNd64; SCNu64
unistd.h: read(fd, buf, count); write(fd, buf, count); close(fd); lseek(fd, offset, whence); fork(); execv(path, argv); execve(path, argv, envp); execvp(file, argv); execl(path, arg, ...); execlp(file, arg, ...); pipe(fds); dup(fd); dup2(from, to); getpid(); getppid(); getuid(); geteuid(); getgid(); getegid(); setsid(); sleep(seconds); usleep(microseconds); alarm(seconds); pause(); access(path, mode); unlink(path); rmdir(path); chdir(path); getcwd(buf, size); link(from, to); symlink(target, path); readlink(path, buf, size); truncate(path, length); ftruncate(fd, length); fsync(fd); isatty(fd); getopt(argc, argv, ""); gethostname(name, size); sysconf(name); chown(path, owner, group); _exit(status); STDIN_FILENO; STDOUT_FILENO; STDERR_FILENO; F_OK; R_OK; W_OK; X_OK; optarg; optind
fcntl.h: open(path, flags); openat(dirfd, path, flags); creat(path, mode); fcntl(fd, cmd, ...); O_RDONLY; O_WRONLY; O_RDWR; O_CREAT; O_TRUNC; O_APPEND; O_EXCL; O_NONBLOCK; O_CLOEXEC; F_GETFL; F_SETFL; F_GETFD; F_SETFD
sys/types.h: ssize_t; pid_t; off_t; mode_t; uid_t; gid_t; dev_t; ino_t
sys/stat.h: stat(path, st); fstat(fd, st); lstat(path, st); mkdir(path, mode); chmod(path, mode); fchmod(fd, mode); umask(mask); mkfifo(path, mode); S_ISREG(mode); S_ISDIR(mode); S_ISLNK(mode)
sys/wait.h: wait(status); waitpid(pid, status, options); WIFEXITED(status); WEXITSTATUS(status); WIFSIGNALED(status); WTERMSIG(status); WNOHANG; WUNTRACED
sys/time.h: gettimeofday(tv, tz)
dirent.h: opendir(path); readdir(dir); closedir(dir); rewinddir(dir); scandir(path, list, filter, compare); DIR
pthread.h: pthread_create(thread, attr, start, arg); pthread_join(thread, result); pthread_detach(thread); pthread_exit(result); pthread_self(); pthread_equal(a, b); pthread_cancel(thread); pthread_mutex_init(mutex, attr); pthread_mutex_lock(mutex); pthread_mutex_trylock(mutex); pthread_mutex_unlock(mutex); pthread_mutex_destroy(mutex); pthread_cond_init(cond, attr); pthread_cond_wait(cond, mutex); pthread_cond_timedwait(cond, mutex, until); pthread_cond_signal(cond); pthread_cond_broadcast(cond); pthread_cond_destroy(cond); pthread_rwlock_rdlock(lock); pthread_rwlock_wrlock(lock); pthread_rwlock_unlock(lock); pthread_once(once, init); pthread_key_create(key, destroy); pthread_getspecific(key); pthread_setspecific(key, value); pthread_t; pthread_mutex_t; pthread_cond_t; pthread_attr_t; pthread_rwlock_t; PTHREAD_MUTEX_INITIALIZER; PTHREAD_COND_INITIALIZER
semaphore.h: sem_init(sem, shared, value); sem_wait(sem); sem_trywait(sem); sem_post(sem); sem_destroy(sem); sem_open(name, flags); sem_close(sem); sem_unlink(name); sem_t
sys/socket.h: socket(domain, type, protocol); bind(fd, addr, len); listen(fd, backlog); accept(fd, addr, len); connect(fd, addr, len); send(fd, buf, len, flags); recv(fd, buf, len, flags); sendto(fd, buf, len, flags, addr, addrlen); recvfrom(fd, buf, len, flags, addr, addrlen); shutdown(fd, how); setsockopt(fd, level, option, value, len); getsockopt(fd, level, option, value, len); getsockname(fd, addr, len); getpeername(fd, addr, len); socketpair(domain, type, protocol, fds); socklen_t; AF_INET; AF_INET6; AF_UNIX; SOCK_STREAM; SOCK_DGRAM; SOL_SOCKET; SO_REUSEADDR
arpa/inet.h: htons(n); htonl(n); ntohs(n); ntohl(n); inet_pton(family, src, dest); inet_ntop(family, src, dest, size); inet_addr(str); inet_ntoa(addr)
netinet/in.h: INADDR_ANY; INADDR_LOOPBACK; IPPROTO_TCP; IPPROTO_UDP; in_addr_t; in_port_t
netdb.h: getaddrinfo(host, service, hints, result); freeaddrinfo(result); gai_strerror(code); getnameinfo(addr, len, host, hostlen, service, servicelen, flags)
poll.h: poll(fds, count, timeout); nfds_t; POLLIN; POLLOUT; POLLERR; POLLHUP
sys/select.h: select(count, readfds, writefds, exceptfds, timeout); FD_ZERO(set); FD_SET(fd, set); FD_CLR(fd, set); FD_ISSET(fd, set); fd_set
sys/mman.h: mmap(addr, length, prot, flags, fd, offset); munmap(addr, length); mprotect(addr, length, prot); msync(addr, length, flags); shm_open(name, flags, mode); shm_unlink(name); PROT_READ; PROT_WRITE; PROT_EXEC; MAP_SHARED; MAP_PRIVATE; MAP_ANONYMOUS; MAP_FAILED
sys/ioctl.h: ioctl(fd, request, ...)
dlfcn.h: dlopen(path, flags); dlsym(handle, name); dlclose(handle); dlerror(); RTLD_LAZY; RTLD_NOW
wchar.h: wcslen(str); wcscpy(dest, src); wcscmp(a, b); wcscat(dest, src); wint_t
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::expand_snippet;

    #[test]
    fn names_of_c_are_complete_calls() {
        let text = |n: &str| expand_snippet(known(n).unwrap().body.as_ref().unwrap(), "", "    ");
        assert_eq!(text("printf"), ("printf(\"\")".into(), vec![8..8, 9..9, 10..10]));
        assert_eq!(text("memcpy"), ("memcpy(dest, src, n)".into(), vec![7..11, 13..16, 18..19, 20..20]));
        assert_eq!(text("fopen").0, "fopen(path, \"r\")");
        assert_eq!(text("getchar").0, "getchar()");
        assert_eq!((known("size_t").unwrap().note, known("return").unwrap().note, known("nothing")), ("stddef.h", "", None));
        // Each name once, each of a header that can be included, and stops of one digit.
        assert_eq!(BY_NAME.len(), KNOWN.len());
        for k in KNOWN.iter() {
            assert!(k.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'), "{k:?}");
            assert!(k.note.is_empty() || k.note == "snippet" || HEADERS.contains(&k.note), "{k:?}");
            assert!(k.body.as_ref().is_none_or(|b| !b.contains("$10")), "{k:?}");
        }
    }

    #[test]
    fn places_in_c_are_recognised() {
        assert_eq!(include("#include <std"), Some((10, false)));
        assert_eq!(include("  # include \"é/a"), Some((13, true)));
        for l in ["#include <stdio.h>", "#include \"a.h\" ", "#include ", "include <a", "#define A <b", "x #include <a"] { assert_eq!(include(l), None, "{l}"); }
        assert_eq!((directive("#inc"), directive("  # def"), directive("#"), directive("#if X"), directive("a #if")), (Some(1), Some(4), Some(1), None, None));
        for (t, code) in [("int a; pr", true), ("// pr", false), ("// a\npr", true), ("/* a\n pr", false), ("/* a **/ pr", true), ("/*/ pr", false), ("f(\"pr", false), ("f(\"\\\"pr", false),
            ("f(\"a\", pr", true), ("'\"' pr", true), ("\"a\n pr", true), ("a / pr", true), ("\"//\" pr", true)] { assert_eq!(in_code(t), code, "{t}"); }
    }
}
