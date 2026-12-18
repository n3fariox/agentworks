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
      // The path launch.cmd ran, which for a link differs from the file run.
      Console.WriteLine("mise=" + Environment.GetCommandLineArgs()[0].Trim('"'));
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

# Symlinks need an elevated session or Developer Mode; without them the link
# cases are skipped, not failed.
$probeLink = Join-Path $Scratch 'link-probe.exe'
cmd /d /c "mklink ""$probeLink"" ""$built"" >nul 2>nul"
$canLink = Test-Path $probeLink
$skipped = 0
# mklink stores a relative target as written, as WinGet-style links may.
function Link-Mise([string]$dir, [string]$target) {
  New-Item -ItemType Directory -Force $dir | Out-Null
  $link = Join-Path $dir 'mise.exe'
  cmd /d /c "mklink ""$link"" ""$target"" >nul"
  if ($LASTEXITCODE) { throw "mklink $link failed" }
  $link
}

function Run-Case {
  param([string]$Name, [scriptblock]$Setup, [hashtable]$Expect, [string]$Arguments = 'agent --stdio', [switch]$Exact, [switch]$Links)
  if ($Links -and -not $canLink) { $script:skipped++; "skip $Name (this session cannot create symlinks)"; return }
  $case = Join-Path $Scratch ('case-' + $script:caseIndex); $script:caseIndex++
  # Expected text may name files in this case's folder as {case}.
  $x = @{}
  foreach ($k in $Expect.Keys) { $x[$k] = if ($Expect[$k] -is [array]) { @($Expect[$k] | ForEach-Object { $_.Replace('{case}', $case) }) } else { $Expect[$k] } }
  $Expect = $x
  $c = @{ case = $case; path = Join-Path $case 'path'; local = Join-Path $case 'local'; programs = Join-Path $case 'programs'; exit = '' }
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

Run-Case 'plain PATH mise that runs is used by its full path' {
  param($e); Place-Mise $e.path ok | Out-Null; & $wingetLocal $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @('mise={case}\path\mise.exe', "mise-dir=$runtime", 'args=agent|--stdio', "runtime-dir=$runtime") }

Run-Case 'symlinked PATH mise runs its absolute target' {
  param($e); $real = Place-Mise (Join-Path $e.case 'real dir') ok; Link-Mise $e.path $real | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise={case}\real dir\mise.exe', 'args=agent|--stdio') } -Links

Run-Case 'symlinked PATH mise runs its relative target' {
  param($e); Place-Mise (Join-Path $e.case 'pkg\bin') ok | Out-Null; Link-Mise $e.path '..\pkg\bin\mise.exe' | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise={case}\pkg\bin\mise.exe') } -Links

Run-Case 'a chain of links is followed to the program' {
  param($e); $real = Place-Mise (Join-Path $e.case 'real') ok
  $mid = Link-Mise (Join-Path $e.case 'mid') $real; Link-Mise $e.path $mid | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise={case}\real\mise.exe') } -Links

Run-Case 'the right link is read among other links' {
  param($e); $real = Place-Mise (Join-Path $e.case 'real') ok; $other = Place-Mise (Join-Path $e.case 'other') broken
  cmd /d /c "mklink ""$(Join-Path $e.path 'not-mise.exe')"" ""$other"" >nul"
  Link-Mise $e.path $real | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise={case}\real\mise.exe') } -Links

Run-Case 'a link to an unrunnable mise runs the worker directly and says why' {
  param($e); $real = Place-Mise (Join-Path $e.case 'real') broken; Link-Mise $e.path $real | Out-Null
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio')
     stderr = @("agentworks: mise skipped: {case}\path\mise.exe (a link to {case}\real\mise.exe) does not run and WinGet's package folders have no mise that does. Starting the worker without it.") } -Links

Run-Case 'a dangling link runs the worker directly' {
  param($e); Link-Mise $e.path (Join-Path $e.case 'gone\mise.exe') | Out-Null
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio'); stderr = @('(a link to {case}\gone\mise.exe) does not run') } -Links

Run-Case 'no mise anywhere runs the worker directly' {
  param($e)
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio', "worker=$worker")
     stderr = @('agentworks: mise skipped: no mise on PATH or in WinGet''s package folders. Starting the worker without it.') }

Run-Case 'unrunnable plain mise runs the worker directly and says why' {
  param($e); Place-Mise $e.path broken | Out-Null
} @{ exit = 0; notStdout = @('mise='); stdout = @('args=agent|--stdio')
     stderr = @("agentworks: mise skipped: {case}\path\mise.exe does not run and WinGet's package folders have no mise that does. Starting the worker without it.") }

Run-Case 'last resort: unrunnable PATH mise, per-user WinGet copy' {
  param($e); Place-Mise $e.path broken | Out-Null; & $wingetLocal $e ok 'Other.Source_x1' | Out-Null; & $wingetMachine $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @('mise={case}\local\Microsoft\WinGet\Packages\jdx.mise_Other.Source_x1\mise\bin\mise.exe', 'args=agent|--stdio') }

Run-Case 'last resort: machine WinGet copy' {
  param($e); Place-Mise $e.path broken | Out-Null; & $wingetLocal $e broken | Out-Null; & $wingetMachine $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true
     stdout = @('mise={case}\programs\WinGet\Packages\jdx.mise_Microsoft.Winget.Source_8wekyb3d8bbwe\mise\bin\mise.exe') }

Run-Case 'last resort: WinGet copy without mise on PATH' {
  param($e); & $wingetLocal $e ok | Out-Null
} @{ exit = 0; stderrEmpty = $true; stdout = @('mise={case}\local\', 'args=agent|--stdio') }

Run-Case 'worker exit code propagates without mise' {
  param($e); $e.exit = '7'
} @{ exit = 7; stdout = @('args=agent|--stdio') } -Exact

Run-Case 'worker exit code propagates through mise' {
  param($e); $e.exit = '9'; Place-Mise $e.path ok | Out-Null
} @{ exit = 9; stdout = @('mise=') } -Exact

# A mise.cmd shim, as some installers put on PATH: it forwards to the real
# program and ends with its exit code.
$miseShim = { param($e)
  New-Item -ItemType Directory -Force $e.path | Out-Null
  Copy-Item $built (Join-Path $e.path 'real-mise.exe')
  Set-Content -Path (Join-Path $e.path 'mise.cmd') -Encoding ASCII -Value (
    "@echo off`r`n" +
    "if ""%~1""==""--version"" exit /b 0`r`n" +
    "echo shim=%~f0`r`n" +
    "call ""%~dp0real-mise.exe"" %*`r`n" +
    "exit /b`r`n")
}

Run-Case 'a mise.cmd shim on PATH is called and returns' {
  param($e); & $miseShim $e
} @{ exit = 0; stderrEmpty = $true; stdout = @('shim={case}\path\mise.cmd', 'args=agent|--stdio') }

Run-Case 'worker exit code propagates through a mise.cmd shim' {
  param($e); $e.exit = '5'; & $miseShim $e
} @{ exit = 5; stdout = @('shim=', 'args=agent|--stdio') } -Exact

Run-Case 'a worker that cannot start fails the launch' {
  param($e); Set-Content -Path $worker -Value 'not a program' -Encoding ASCII
} @{ exit = 'nonzero'; notStdout = @('args=') }

Run-Case 'worker protocol probe passes through' {
  param($e)
} @{ exit = 0; stdout = @('args=--worker-protocol') } -Arguments '--worker-protocol' -Exact

Remove-Item -Recurse -Force $Scratch
if ($skipped) { "$skipped symlink case(s) skipped." }
if ($failures) { "$failures case(s) failed"; exit 1 }
'All launch.cmd cases passed.'
