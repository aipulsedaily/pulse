# Start a console program with NO window, ever (dot-source this file).
#
# `Start-Process -WindowStyle Hidden` is not enough: where Windows Terminal
# is the default console host, a console program started with a new console
# (wsl.exe, ssh.exe, a debug pulse.exe, cmd.exe) is handed to Windows
# Terminal, which ignores the hidden window style, and every call leaves a
# "[process exited with code N]" window on the user's desktop. This calls
# CreateProcessW with CREATE_NO_WINDOW (a console the process owns, never
# shown) and bInheritHandles = FALSE (no caller pipe is held open by a
# long-lived child, so a CI step reading this script's output still ends).
#
#   $p = Start-NoWindow 'wsl.exe -l -q'                          # a Process
#   $p = Start-NoWindow 'wsl.exe -l -q' -Out C:\t\o.txt          # stdout+stderr to files
#   $p.WaitForExit(30000); $p.ExitCode
#
# -Out redirects through `cmd.exe /d /c "<cmd> 1> out 2> out.err"` (cmd
# inherits the hidden console and opens the files itself).
if (-not ('PulseNoWin.Spawn' -as [type])) {
    Add-Type -Namespace PulseNoWin -Name Spawn -MemberDefinition @'
[StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
public struct STARTUPINFO {
    public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
    public int dwX; public int dwY; public int dwXSize; public int dwYSize; public int dwXCountChars;
    public int dwYCountChars; public int dwFillAttribute; public int dwFlags; public short wShowWindow;
    public short cbReserved2; public System.IntPtr lpReserved2; public System.IntPtr hStdInput;
    public System.IntPtr hStdOutput; public System.IntPtr hStdError;
}
[StructLayout(LayoutKind.Sequential)]
public struct PROCESS_INFORMATION { public System.IntPtr hProcess; public System.IntPtr hThread; public int dwProcessId; public int dwThreadId; }
[DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern bool CreateProcessW(string app, System.Text.StringBuilder cmd, System.IntPtr pa, System.IntPtr ta,
    bool inherit, uint flags, System.IntPtr env, string cwd, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
[DllImport("kernel32.dll")] public static extern bool CloseHandle(System.IntPtr h);
[DllImport("kernel32.dll", SetLastError = true)] public static extern uint ResumeThread(System.IntPtr h);
[DllImport("kernel32.dll", SetLastError = true)] public static extern bool TerminateProcess(System.IntPtr h, uint code);
[DllImport("kernel32.dll", SetLastError = true)] public static extern uint WaitForSingleObject(System.IntPtr h, uint ms);
// The rig's own test (spawn_audit's nowin test): the resume fails as a
// failed ResumeThread does. Never set otherwise.
public static bool FailResumeForTest;
public static System.Diagnostics.Process Start(string cmdline, string cwd) {
    const uint CREATE_NO_WINDOW = 0x08000000, CREATE_UNICODE_ENVIRONMENT = 0x00000400, CREATE_SUSPENDED = 0x00000004;
    var si = new STARTUPINFO(); si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
    PROCESS_INFORMATION pi;
    if (!CreateProcessW(null, new System.Text.StringBuilder(cmdline), System.IntPtr.Zero, System.IntPtr.Zero, false,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED, System.IntPtr.Zero, cwd, ref si, out pi))
        throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
    // Created suspended: the Process (with its own handle) is taken while
    // the child cannot have ended — its exit code is never lost.
    // R16-E (Astra 16b): the resume is CHECKED (0xFFFFFFFF is failure; a
    // previous count above 1 leaves the thread suspended), and a child that
    // was not resumed, or whose Process could not be taken, is ended and
    // waited for before the error is thrown: no suspended child is left
    // behind holding whatever it was started for.
    System.Diagnostics.Process p = null;
    try {
        p = System.Diagnostics.Process.GetProcessById(pi.dwProcessId);
        var h = p.Handle;
        uint prev = FailResumeForTest ? 0xFFFFFFFF : ResumeThread(pi.hThread);
        int err = FailResumeForTest ? 6 : Marshal.GetLastWin32Error();
        if (prev == 0xFFFFFFFF || prev > 1)
            throw new System.ComponentModel.Win32Exception(err, "ResumeThread failed for pid " + pi.dwProcessId + " (returned " + prev + ", error " + err + "); the child was ended");
    } catch {
        TerminateProcess(pi.hProcess, 1);
        WaitForSingleObject(pi.hProcess, 10000);
        if (p != null) p.Dispose();
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        throw;
    }
    CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
    return p;
}
'@
}
function Start-NoWindow([Parameter(Mandatory)][string]$CommandLine, [string]$Out, [string]$Cwd = (Get-Location).Path) {
    if ($Out) { $CommandLine = "cmd.exe /d /c `"$CommandLine 1> `"$Out`" 2> `"$Out.err`"`"" }
    [PulseNoWin.Spawn]::Start($CommandLine, $Cwd)
}
