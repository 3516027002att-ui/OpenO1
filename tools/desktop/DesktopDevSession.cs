// Rune launches dx/cargo in a separate process group. A Windows Job keeps
// those descendants tied to this session even when the terminal disappears.
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace OpenO1
{
    public sealed class DesktopDevSession : IDisposable
    {
        private const int JobObjectExtendedLimitInformation = 9;
        private const uint KillOnJobClose = 0x2000;
        private readonly SafeFileHandle job;
        public Process Process { get; private set; }

        [StructLayout(LayoutKind.Sequential)]
        private struct JobLimits
        {
            public long ProcessTime, JobTime;
            public uint Flags;
            public UIntPtr MinWorkingSet, MaxWorkingSet;
            public uint ActiveProcesses;
            public UIntPtr Affinity;
            public uint PriorityClass, SchedulingClass;
            public ulong ReadOps, WriteOps, OtherOps, ReadBytes, WriteBytes, OtherBytes;
            public UIntPtr ProcessMemory, JobMemory, PeakProcessMemory, PeakJobMemory;
        }

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        private static extern SafeFileHandle CreateJobObject(IntPtr attributes, string name);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool SetInformationJobObject(SafeFileHandle job, int infoClass,
            ref JobLimits limits, int size);
        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool AssignProcessToJobObject(SafeFileHandle job, IntPtr process);

        public DesktopDevSession(string exe, string args, string directory)
        {
            job = CreateJobObject(IntPtr.Zero, null);
            if (job.IsInvalid) throw new Win32Exception();
            try
            {
                var limits = new JobLimits { Flags = KillOnJobClose };
                if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, ref limits,
                    Marshal.SizeOf(typeof(JobLimits)))) throw new Win32Exception();
                Process = Process.Start(new ProcessStartInfo(exe, args) {
                    UseShellExecute = false, WorkingDirectory = directory
                });
                if (!AssignProcessToJobObject(job, Process.Handle))
                {
                    var error = new Win32Exception();
                    if (!Process.HasExited) Process.Kill();
                    throw error;
                }
            }
            catch
            {
                Dispose();
                throw;
            }
        }

        public void Dispose()
        {
            job.Dispose();
            if (Process != null) Process.Dispose();
        }
    }
}
