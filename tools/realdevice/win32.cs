using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;

public static class SlWin32 {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct STARTUPINFO {
    public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
    public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
    public short wShowWindow, cbReserved2; public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
  }
  [StructLayout(LayoutKind.Sequential)]
  struct PROCESS_INFORMATION { public IntPtr hProcess, hThread; public int dwProcessId, dwThreadId; }
  [StructLayout(LayoutKind.Sequential)]
  struct TOKEN_MANDATORY_LABEL { public SID_AND_ATTRIBUTES Label; }
  [StructLayout(LayoutKind.Sequential)]
  struct SID_AND_ATTRIBUTES { public IntPtr Sid; public uint Attributes; }
  [StructLayout(LayoutKind.Sequential)]
  struct LUID { public uint LowPart; public int HighPart; }
  [StructLayout(LayoutKind.Sequential)]
  struct TOKEN_PRIVILEGES { public uint PrivilegeCount; public LUID Luid; public uint Attributes; }
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct PROFILEINFO {
    public int dwSize; public int dwFlags; public string lpUserName; public string lpProfilePath;
    public string lpDefaultPath; public string lpServerName; public string lpPolicyPath; public IntPtr hProfile;
  }

  [DllImport("user32.dll", SetLastError = true)] static extern IntPtr GetProcessWindowStation();
  [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenWindowStationW(string name, bool inherit, uint access);
  [DllImport("user32.dll", SetLastError = true)] static extern bool CloseWindowStation(IntPtr hWinSta);
  [DllImport("user32.dll", SetLastError = true)] static extern IntPtr GetThreadDesktop(uint dwThreadId);
  [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr OpenDesktopW(string name, uint flags, bool inherit, uint access);
  [DllImport("user32.dll", SetLastError = true)] static extern bool CloseDesktop(IntPtr hDesktop);
  [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
  [DllImport("user32.dll", SetLastError = true)] static extern bool GetUserObjectSecurity(IntPtr hObj, ref uint pSIRequested, byte[] pSID, uint nLength, out uint lpnLengthNeeded);
  [DllImport("user32.dll", SetLastError = true)] static extern bool SetUserObjectSecurity(IntPtr hObj, ref uint pSIRequested, byte[] pSID);
  [DllImport("userenv.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern int CreateProfile(string sid, string user, StringBuilder path, uint cch);
  [DllImport("userenv.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool LoadUserProfileW(IntPtr hToken, ref PROFILEINFO lpProfileInfo);
  [DllImport("userenv.dll", SetLastError = true)] static extern bool UnloadUserProfile(IntPtr hToken, IntPtr hProfile);
  [DllImport("userenv.dll", SetLastError = true)] static extern bool CreateEnvironmentBlock(out IntPtr lpEnvironment, IntPtr hToken, bool bInherit);
  [DllImport("userenv.dll", SetLastError = true)] static extern bool DestroyEnvironmentBlock(IntPtr lpEnvironment);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool LogonUserW(string user, string domain, string pass, int logonType, int provider, out IntPtr phToken);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessWithTokenW(IntPtr hToken, int logonFlags, string appName, StringBuilder cmdLine, int creationFlags, IntPtr env, string curDir, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessAsUserW(IntPtr hToken, string appName, StringBuilder cmdLine, IntPtr procAttr, IntPtr threadAttr, bool inherit, int creationFlags, IntPtr env, string curDir, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SaferCreateLevel(uint scopeId, uint levelId, uint openFlags, out IntPtr levelHandle, IntPtr reserved);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SaferComputeTokenFromLevel(IntPtr levelHandle, IntPtr inToken, out IntPtr outToken, uint flags, IntPtr reserved);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SaferCloseLevel(IntPtr levelHandle);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool SetTokenInformation(IntPtr tokenHandle, int infoClass, ref TOKEN_MANDATORY_LABEL info, int length);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr proc, uint access, out IntPtr token);
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool LookupPrivilegeValueW(string sys, string name, out LUID luid);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool AdjustTokenPrivileges(IntPtr token, bool disableAll, ref TOKEN_PRIVILEGES newState, int bufLen, IntPtr prev, IntPtr retLen);
  [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
  [DllImport("kernel32.dll", SetLastError = true)] static extern uint WaitForSingleObject(IntPtr hHandle, uint ms);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr hProcess, out uint code);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);

  static void EnablePriv(string name) {
    IntPtr tok;
    if (!OpenProcessToken(GetCurrentProcess(), 0x28, out tok)) return;
    try {
      LUID luid;
      if (!LookupPrivilegeValueW(null, name, out luid)) return;
      var tp = new TOKEN_PRIVILEGES { PrivilegeCount = 1, Luid = luid, Attributes = 2 };
      AdjustTokenPrivileges(tok, false, ref tp, 0, IntPtr.Zero, IntPtr.Zero);
    } finally { CloseHandle(tok); }
  }

  static void GrantHandle(IntPtr h, SecurityIdentifier sid) {
    if (h == IntPtr.Zero) return;
    uint si = 4, need = 0;
    GetUserObjectSecurity(h, ref si, null, 0, out need);
    if (need == 0) return;
    byte[] buf = new byte[need];
    if (!GetUserObjectSecurity(h, ref si, buf, need, out need)) return;
    var sd = new RawSecurityDescriptor(buf, 0);
    if (sd.DiscretionaryAcl == null) return;
    sd.DiscretionaryAcl.InsertAce(0, new CommonAce(AceFlags.None, AceQualifier.AccessAllowed, 0x10000000, sid, false, null));
    byte[] outBuf = new byte[sd.BinaryLength];
    sd.GetBinaryForm(outBuf, 0);
    SetUserObjectSecurity(h, ref si, outBuf);
  }

  public static string SetupStandardUser(string user) {
    var sid = (SecurityIdentifier)new NTAccount(user).Translate(typeof(SecurityIdentifier));
    try { GrantHandle(GetProcessWindowStation(), sid); } catch {}
    try { GrantHandle(GetThreadDesktop(GetCurrentThreadId()), sid); } catch {}
    IntPtr ws = OpenWindowStationW("WinSta0", false, 0x00060000);
    if (ws != IntPtr.Zero) { try { GrantHandle(ws, sid); } catch {} finally { CloseWindowStation(ws); } }
    IntPtr dk = OpenDesktopW("Default", 0, false, 0x00060000);
    if (dk != IntPtr.Zero) { try { GrantHandle(dk, sid); } catch {} finally { CloseDesktop(dk); } }
    var sb = new StringBuilder(260);
    int hr = CreateProfile(sid.Value, user, sb, (uint)sb.Capacity);
    if (hr != 0 && hr != unchecked((int)0x800700B7)) throw new Win32Exception(hr);
    return sid.Value;
  }

  public static int RunAsUser(string user, string pass, string cmdLine, string workDir, int waitMs) {
    EnablePriv("SeImpersonatePrivilege");
    EnablePriv("SeIncreaseQuotaPrivilege");
    EnablePriv("SeAssignPrimaryTokenPrivilege");
    EnablePriv("SeRestorePrivilege");
    EnablePriv("SeBackupPrivilege");
    IntPtr hToken;
    if (!LogonUserW(user, ".", pass, 2, 0, out hToken)) throw new Win32Exception(Marshal.GetLastWin32Error());
    var prof = new PROFILEINFO { dwSize = Marshal.SizeOf<PROFILEINFO>(), dwFlags = 1, lpUserName = user };
    bool loaded = LoadUserProfileW(hToken, ref prof);
    IntPtr env = IntPtr.Zero;
    try {
      if (!CreateEnvironmentBlock(out env, hToken, false)) throw new Win32Exception(Marshal.GetLastWin32Error());
      var si = new STARTUPINFO { cb = Marshal.SizeOf<STARTUPINFO>(), lpDesktop = "winsta0\\default" };
      PROCESS_INFORMATION pi;
      var cmd = new StringBuilder(cmdLine);
      if (!CreateProcessWithTokenW(hToken, 1, null, cmd, 0x00000400, env, workDir, ref si, out pi)) {
        cmd = new StringBuilder(cmdLine);
        if (!CreateProcessAsUserW(hToken, null, cmd, IntPtr.Zero, IntPtr.Zero, false, 0x00000400, env, workDir, ref si, out pi))
          throw new Win32Exception(Marshal.GetLastWin32Error());
      }
      if (loaded && prof.hProfile != IntPtr.Zero) { UnloadUserProfile(hToken, prof.hProfile); loaded = false; }
      try {
        if (waitMs <= 0) return pi.dwProcessId;
        WaitForSingleObject(pi.hProcess, (uint)waitMs);
        uint code = 259;
        GetExitCodeProcess(pi.hProcess, out code);
        return (int)code;
      } finally {
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
      }
    } finally {
      if (loaded && prof.hProfile != IntPtr.Zero) UnloadUserProfile(hToken, prof.hProfile);
      if (env != IntPtr.Zero) DestroyEnvironmentBlock(env);
      CloseHandle(hToken);
    }
  }

  public static int LaunchMedium(string cmdLine, string workDir) {
    EnablePriv("SeImpersonatePrivilege");
    IntPtr hLevel;
    if (!SaferCreateLevel(2, 0x20000, 1, out hLevel, IntPtr.Zero)) throw new Win32Exception(Marshal.GetLastWin32Error());
    try {
      IntPtr hToken;
      if (!SaferComputeTokenFromLevel(hLevel, IntPtr.Zero, out hToken, 0, IntPtr.Zero)) throw new Win32Exception(Marshal.GetLastWin32Error());
      try {
        var medSid = new SecurityIdentifier("S-1-16-8192");
        byte[] sidBytes = new byte[medSid.BinaryLength];
        medSid.GetBinaryForm(sidBytes, 0);
        GCHandle pin = GCHandle.Alloc(sidBytes, GCHandleType.Pinned);
        try {
          var tml = new TOKEN_MANDATORY_LABEL { Label = new SID_AND_ATTRIBUTES { Sid = pin.AddrOfPinnedObject(), Attributes = 0x20 } };
          SetTokenInformation(hToken, 25, ref tml, Marshal.SizeOf<TOKEN_MANDATORY_LABEL>());
        } finally { pin.Free(); }
        var si = new STARTUPINFO { cb = Marshal.SizeOf<STARTUPINFO>(), lpDesktop = "winsta0\\default" };
        PROCESS_INFORMATION pi;
        var cmd = new StringBuilder(cmdLine);
        if (!CreateProcessAsUserW(hToken, null, cmd, IntPtr.Zero, IntPtr.Zero, false, 0, IntPtr.Zero, workDir, ref si, out pi)) {
          cmd = new StringBuilder(cmdLine);
          if (!CreateProcessWithTokenW(hToken, 0, null, cmd, 0, IntPtr.Zero, workDir, ref si, out pi))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        return pi.dwProcessId;
      } finally { CloseHandle(hToken); }
    } finally { SaferCloseLevel(hLevel); }
  }
}
