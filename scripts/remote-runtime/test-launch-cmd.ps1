# Exercises launch.cmd on Windows against stub mise.exe and agentworks.exe
# binaries, in a scratch folder. Run it through scripts/windows-launch-test.sh,
# or on a Windows host: powershell -File test-launch-cmd.ps1 -Launch launch.cmd
# Windows PowerShell 5.1 is enough; the stubs are compiled with its C# compiler.
param(
  [Parameter(Mandatory = $true)][string]$Launch,
  # A folder name with a space, like many profile paths.
  [string]$Scratch = (Join-Path $env:TEMP ("agentworks launch test " + [guid]::NewGuid()))
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$stub = @'
using System;
using System.Diagnostics;
using System.Linq;
public static class Stub {
  static string Quote(string a) { return a.Length > 0 && a.IndexOfAny(new[] {' ', '\t', '"'}) < 0 ? a : "\"" + a.Replace("\"", "\\\"") + "\""; }
  public static int Main(string[] args) {
    string self = Process.GetCurrentProcess().MainModule.FileName;
    if (self.EndsWith("mise.exe", StringComparison.OrdinalIgnoreCase)) {
      if (args.Length == 1 && args[0] == "--version") { Console.WriteLine("stub mise"); return 0; }
      // mise -C <dir> exec -- <program> <args...>
      if (args.Length < 5 || args[0] != "-C" || args[2] != "exec" || args[3] != "--") { Console.Error.WriteLine("stub mise: unexpected " + string.Join(" ", args)); return 90; }
      Console.WriteLine("mise=" + self);
      Console.WriteLine("mise-dir=" + args[1]);
      var start = new ProcessStartInfo(args[4], string.Join(" ", args.Skip(5).Select(Quote))) { UseShellExecute = false };
      var child = Process.Start(start);
      child.WaitForExit();
      return child.ExitCode;
    }
    Console.WriteLine("worker=" + self);
    Console.WriteLine("args=" + string.Join("|", args));
    Console.WriteLine("runtime-dir=" + Environment.GetEnvironmentVariable("AGENTWORKS_RUNTIME_DIR"));
    string code = Environment.GetEnvironmentVariable("STUB_WORKER_EXIT");
    return string.IsNullOrEmpty(code) ? 0 : int.Parse(code);
  }
}
'@

New-Item -ItemType Directory -Force $Scratch | Out-Null
$built = Join-Path $Scratch 'stub.exe'
Add-Type -TypeDefinition $stub -Language CSharp -OutputAssembly $built -OutputType ConsoleApplication -ReferencedAssemblies System.Core

$runtime = Join-Path $Scratch 'release'
New-Item -ItemType Directory -Force $runtime | Out-Null
Copy-Item $Launch (Join-Path $runtime 'launch.cmd')
$worker = Join-Path $runtime 'agentworks.exe'

$failures = 0
function Place-Mise([string]$dir, [string]$kind) {
  New-Item -ItemType Directory -Force $dir | Out-Null
  $file = Join-Path $dir 'mise.exe'
  # Not a program: Windows refuses to start it, like the WinGet symlink over SSH.
  if ($kind -eq 'broken') { Set-Content -Path $file -Value 'not a program' -Encoding ASCII }
  else { Copy-Item $built $file }
  $file
}

function Run-Case {
  param([string]$Name, [scriptblock]$Setup, [hashtable]$Expect, [string]$Arguments = 'agent --stdio', [switch]$Exact)
  $case = Join-Path $Scratch ('case-' + $script:caseIndex); $script:caseIndex++
  $c = @{ path = Join-Path $case 'path'; local = Join-Path $case 'local'; programs = Join-Path $case 'programs'; exit = '' }
  New-Item -ItemType Directory -Force $c.path, $c.local, $c.programs | Out-Null
  Copy-Item $built $worker -Force
  & $Setup $c
  $psi = New-Object Diagnostics.ProcessStartInfo 'cmd.exe'
  $target = Join-Path $runtime 'launch.cmd'
  if (-not $Exact) {
    # Windows resets %ProgramFiles% in every new process, so a wrapper sets it
    # inside cmd and then hands over to launch.cmd in the same process.
    $target = Join-Path $case 'run.cmd'
    Set-Content -Path $target -Encoding ASCII -Value ("@set ""ProgramFiles=$($c.programs)""`r`n@""$(Join-Path $runtime 'launch.cmd')"" %*")
  }
  # The shape of the saved reconnect command.
  $psi.Arguments = '/d /c "' + $target + '" ' + $Arguments
  $psi.UseShellExecute = $false
  $psi.RedirectStandardOutput = $true
  $psi.RedirectStandardError = $true
  $psi.EnvironmentVariables['PATH'] = "$($c.path);$env:SystemRoot\System32;$env:SystemRoot"
  $psi.EnvironmentVariables['LOCALAPPDATA'] = $c.local
  $psi.EnvironmentVariables['ProgramFiles'] = $c.programs
  $psi.EnvironmentVariables['STUB_WORKER_EXIT'] = $c.exit
  $p = [Diagnostics.Process]::Start($psi)
  $out = $p.StandardOutput.ReadToEndAsync(); $err = $p.StandardError.ReadToEndAsync()
  $p.WaitForExit()
  $stdout = $out.Result; $stderr = $err.Result
  $problems = @()
  if ($Expect.exit -eq 'nonzero') { if ($p.ExitCode -eq 0) { $problems += 'exit 0, expected a failure' } }
  elseif ($p.ExitCode -ne $Expect.exit) { $problems += "exit $($p.ExitCode), expected $($Expect.exit)" }
  foreach ($line in $Expect.stdout) { if (-not $stdout.Contains($line)) { $problems += "stdout lacks: $line" } }
  foreach ($line in $Expect.notStdout) { if ($stdout.Contains($line)) { $problems += "stdout has: $line" } }
  foreach ($line in $Expect.stderr) { if (-not $stderr.Contains($line)) { $problems += "stderr lacks: $line" } }
  if ($Expect.ContainsKey('stderrEmpty') -and $stderr.Trim()) { $problems += 'stderr not empty' }
  if ($problems) {
    $script:failures++
    "FAIL $Name"
    $problems | ForEach-Object { "  $_" }
    "  --- stdout`n$stdout  --- stderr`n$stderr"
  } else {
    "ok   $Name"
  }
}
$script:caseIndex = 0
$wingetLocal = { param($e, $kind, $source = 'Microsoft.Winget.Source_8wekyb3d8bbwe')
  Place-Mise (Join-Path $e.local "Microsoft\WinGet\Packages\jdx.mise_$source\mise\bin") $kind }
$wingetMachine = { param($e, $kind)
  Place-Mise (Join-Path $e.programs 'WinGet\Packages\jdx.mise_Microsoft.Winget.Source_8wekyb3d8bbwe\mise\bin') $kind }

Run-Case 'PATH mise that runs is used as before' {
  param($e); Place-Mise $e.path ok | Out-Null; & $wingetLocal $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @("mise=$(Join-Path $Scratch 'case-0\path\mise.exe')", "mise-dir=$runtime", 'args=agent|--stdio', "runtime-dir=$runtime") }

Run-Case 'no mise anywhere runs the worker directly' {
  param($e)
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio', "worker=$worker")
     stderr = @('agentworks: mise skipped: no mise on PATH or in WinGet''s package folders. Starting the worker without it.') }

Run-Case 'broken PATH mise falls back to the per-user WinGet copy' {
  param($e); Place-Mise $e.path broken | Out-Null; & $wingetLocal $e ok 'Other.Source_x1' | Out-Null; & $wingetMachine $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @("mise=$(Join-Path $Scratch 'case-2\local\Microsoft\WinGet\Packages\jdx.mise_Other.Source_x1\mise\bin\mise.exe')", 'args=agent|--stdio') }

Run-Case 'broken PATH mise falls back to the machine WinGet copy' {
  param($e); Place-Mise $e.path broken | Out-Null; & $wingetLocal $e broken | Out-Null; & $wingetMachine $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @("mise=$(Join-Path $Scratch 'case-3\programs\WinGet\Packages\jdx.mise_Microsoft.Winget.Source_8wekyb3d8bbwe\mise\bin\mise.exe')") }

Run-Case 'WinGet copy is found without mise on PATH' {
  param($e); & $wingetLocal $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise=', 'args=agent|--stdio') }

Run-Case 'no runnable mise runs the worker directly and says why' {
  param($e); Place-Mise $e.path broken | Out-Null; & $wingetLocal $e broken | Out-Null; & $wingetMachine $e broken | Out-Null
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio')
     stderr = @("agentworks: mise skipped: $(Join-Path $Scratch 'case-5\path\mise.exe') does not run and WinGet's package folders have no mise that does. Starting the worker without it.") }

Run-Case 'worker exit code propagates without mise' {
  param($e); $e.exit = '7'
} @{ exit = 7; stdout = @('args=agent|--stdio') } -Exact

Run-Case 'worker exit code propagates through mise' {
  param($e); $e.exit = '9'; Place-Mise $e.path ok | Out-Null
} @{ exit = 9; stdout = @('mise=') } -Exact

Run-Case 'a worker that cannot start fails the launch' {
  param($e); Set-Content -Path $worker -Value 'not a program' -Encoding ASCII
} @{ exit = 'nonzero'; notStdout = @('args=') }

Run-Case 'worker protocol probe passes through' {
  param($e)
} @{ exit = 0; stdout = @('args=--worker-protocol') } -Arguments '--worker-protocol' -Exact

Remove-Item -Recurse -Force $Scratch
if ($failures) { "$failures case(s) failed"; exit 1 }
'All launch.cmd cases passed.'
