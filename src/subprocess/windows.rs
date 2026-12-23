//! Windows suspended creation and kill-on-close Job Object containment.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, PipeReader, PipeWriter},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::{Command, ExitStatus},
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Pipes::PeekNamedPipe,
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use super::{HelperError, TEARDOWN_GRACE};
const GRACE_MS: u32 = TEARDOWN_GRACE.as_millis() as u32;

pub(super) struct Process {
    child: OwnedHandle,
    job: OwnedHandle,
}

// CreateProcessW takes a mutable UTF-16 command line. Quote the program
// unconditionally and quote arguments only when empty or containing spaces,
// tabs, or double quotes, doubling backslashes before quotes (and closing
// quote) so cmd.exe switches like /D and /C remain unquoted.
fn quote(line: &mut Vec<u16>, arg: &OsStr, always: bool) {
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let needs_quotes = always
        || arg.is_empty()
        || arg
            .encode_wide()
            .any(|unit| unit == SPACE || unit == TAB || unit == QUOTE);
    if !needs_quotes {
        line.extend(arg.encode_wide());
        return;
    }
    line.push(QUOTE);
    let mut slashes = 0;
    for unit in arg.encode_wide() {
        if unit == SLASH {
            slashes += 1;
        } else {
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(SLASH, slashes + 1));
            }
            slashes = 0;
        }
        line.push(unit);
    }
    line.extend(std::iter::repeat_n(SLASH, slashes));
    line.push(QUOTE);
}

fn command_line(command: &Command) -> Result<Vec<u16>, HelperError> {
    let program = command.get_program();
    if program.is_empty()
        || program.encode_wide().any(|c| c == b'"' as u16)
        || Path::new(program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
    {
        return Err(HelperError::SpawnFailed);
    }
    let mut line = Vec::new();
    quote(&mut line, program, true);
    for arg in command.get_args() {
        line.push(b' ' as u16);
        quote(&mut line, arg, false);
    }
    if line.contains(&0) {
        return Err(HelperError::SpawnFailed);
    }
    line.push(0);
    Ok(line)
}

fn environment(command: &Command) -> Vec<u16> {
    let mut block = Vec::new();
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            block.extend(key.encode_wide());
            block.push(b'=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn job() -> Result<OwnedHandle, HelperError> {
    // SAFETY: anonymous non-inheritable job. Only a successful call transfers ownership.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(HelperError::ContainmentUnavailable);
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(HelperError::ContainmentUnavailable);
        }
        Ok(job)
    }
}

pub(super) fn spawn(
    command: Command,
    stdin: PipeReader,
    stdout: PipeWriter,
) -> Result<Process, HelperError> {
    let mut line = command_line(&command)?;
    let env = environment(&command);
    let job = job()?;
    let stderr = File::options()
        .write(true)
        .open("NUL")
        .map_err(|_| HelperError::Io)?;
    let handles = [
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: the three child handles, aligned attribute storage, command line
    // and environment stay live until CreateProcessW has copied them.
    unsafe {
        for handle in handles {
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(HelperError::ContainmentUnavailable);
            }
        }
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let attributes = storage.as_mut_ptr().cast();
        if bytes == 0 || InitializeProcThreadAttributeList(attributes, 1, 0, &mut bytes) == 0 {
            return Err(HelperError::ContainmentUnavailable);
        }
        startup.lpAttributeList = attributes;
        let restricted = UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        ) != 0;
        let created = restricted
            && CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_SUSPENDED
                    | CREATE_NO_WINDOW
                    | CREATE_UNICODE_ENVIRONMENT
                    | EXTENDED_STARTUPINFO_PRESENT,
                env.as_ptr().cast(),
                null(),
                &startup.StartupInfo,
                &mut info,
            ) != 0;
        DeleteProcThreadAttributeList(attributes);
        if !restricted {
            return Err(HelperError::ContainmentUnavailable);
        }
        if !created {
            return Err(HelperError::SpawnFailed);
        }
        let child = OwnedHandle::from_raw_handle(info.hProcess);
        let thread = OwnedHandle::from_raw_handle(info.hThread);
        if AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
            || ResumeThread(thread.as_raw_handle()) == u32::MAX
        {
            TerminateProcess(child.as_raw_handle(), 1);
            WaitForSingleObject(child.as_raw_handle(), GRACE_MS);
            return Err(HelperError::ContainmentUnavailable);
        }
        Ok(Process { child, job })
    }
}

pub(super) fn available(pipe: &PipeReader, exited: bool) -> io::Result<usize> {
    let mut bytes = 0;
    // SAFETY: only lpTotalBytesAvail is requested, from a live pipe.
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut bytes,
            null_mut(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::BrokenPipe {
            return Err(error);
        }
    } else if exited && bytes == 0 {
        // An empty successful peek still has a writer. Only a broken pipe
        // proves EOF after draining the leader's buffered output.
        return Err(io::ErrorKind::BrokenPipe.into());
    }
    Ok(bytes as usize)
}

impl Process {
    pub(super) fn exited(&self) -> io::Result<bool> {
        match unsafe { WaitForSingleObject(self.child.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn exit_status(&self) -> io::Result<Option<ExitStatus>> {
        if !self.exited()? {
            return Ok(None);
        }
        let mut code = 0;
        if unsafe { GetExitCodeProcess(self.child.as_raw_handle(), &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(ExitStatus::from_raw(code)))
    }
}

#[test]
fn command_line_quotes_program_and_only_needed_arguments() {
    let mut command = Command::new(r"C:\Windows\System32\cmd.exe");
    command.args(["/D", "/C", "", "set A=1&&echo ok", r#"a"b\"#, r"plain\path"]);
    let line = command_line(&command).unwrap();
    assert_eq!(line.last(), Some(&0));
    let actual = String::from_utf16(&line[..line.len() - 1]).unwrap();
    assert_eq!(
        actual,
        r#""C:\Windows\System32\cmd.exe" /D /C "" "set A=1&&echo ok" "a\"b\\" plain\path"#
    );
}

#[test]
fn empty_pipe_requires_writer_closure_after_exit() {
    use std::io::{Read, Write};

    const EXIT_CHILD: &str = "DESKDIVE_SUBPROCESS_EXIT7";
    if std::env::var_os(EXIT_CHILD).is_some() {
        std::process::exit(7);
    }

    let (stdin, _input) = io::pipe().unwrap();
    let (mut reader, mut writer) = io::pipe().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--nocapture",
            "empty_pipe_requires_writer_closure_after_exit",
        ])
        .env_clear()
        .env(EXIT_CHILD, "1");
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let process = spawn(command, stdin, writer.try_clone().unwrap()).unwrap();
    assert_eq!(
        unsafe { WaitForSingleObject(process.child.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
    assert_eq!(process.exit_status().unwrap().unwrap().code(), Some(7));
    let banner = available(&reader, true).unwrap();
    if banner > 0 {
        reader.read_exact(&mut vec![0; banner]).unwrap();
    }
    writer.write_all(b"pass\n").unwrap();
    assert_eq!(available(&reader, true).unwrap(), 5);
    reader.read_exact(&mut [0; 5]).unwrap();
    assert_eq!(
        available(&reader, true).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    drop(writer);
    assert_eq!(available(&reader, true).unwrap(), 0);
}

impl Drop for Process {
    fn drop(&mut self) {
        // Closing stdin requests graceful shutdown. Kill the entire job even
        // after a clean leader exit, then wait on the retained process handle.
        unsafe {
            WaitForSingleObject(self.child.as_raw_handle(), GRACE_MS);
            TerminateJobObject(self.job.as_raw_handle(), 1);
            WaitForSingleObject(self.child.as_raw_handle(), GRACE_MS);
        }
    }
}
