//! `powerpc.library` (WarpOS) LVO (library vector offset) metadata table.
//!
//! # Provenance
//!
//! AROS has no interface description of this library, so `tools/gen_lvos.py`
//! has nothing to read. The names, offsets and registers here are those of
//! `powerpc_lib.fd` in Haage & Partner's WarpUP 5.1 developer files (Aminet
//! `misc/os/WarpUP_V51Upd`): 14 functions called from 68k code, then, from
//! -300, the functions called from PowerPC code. Only those facts are taken
//! from it, none of its text.
//!
//! The PowerPC functions take their arguments in `r4` and up, with the
//! library base in `r3`, which [`ArgReg`] can't express: their `args` are
//! empty, and [`ppc_signature`] says how many each has.

use crate::cpu::{AddressRegister, DataRegister};
use crate::lvos::{ArgReg, LvoEntry};

/// The offset of the first function called from PowerPC code (`Run68K`).
/// Those above it, down from -30, are called from 68k code.
pub const FIRST_PPC_LVO: i32 = -300;

/// The full `powerpc.library` LVO table, library version 16.
pub static POWERPC_LVOS: &[LvoEntry] = &[
    LvoEntry {
        name: "RunPPC",
        lvo: -30,
        args: &[ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "WaitForPPC",
        lvo: -36,
        args: &[ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "GetCPU",
        lvo: -42,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "PowerDebugMode",
        lvo: -48,
        args: &[ArgReg::D(DataRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "AllocVec32",
        lvo: -54,
        args: &[ArgReg::D(DataRegister(0)), ArgReg::D(DataRegister(1))],
        private: false,
    },
    LvoEntry {
        name: "FreeVec32",
        lvo: -60,
        args: &[ArgReg::A(AddressRegister(1))],
        private: false,
    },
    LvoEntry {
        name: "SPrintF68K",
        lvo: -66,
        args: &[ArgReg::A(AddressRegister(0)), ArgReg::A(AddressRegister(1))],
        private: false,
    },
    LvoEntry {
        name: "AllocXMsg",
        lvo: -72,
        args: &[ArgReg::D(DataRegister(0)), ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "FreeXMsg",
        lvo: -78,
        args: &[ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "PutXMsg",
        lvo: -84,
        args: &[ArgReg::A(AddressRegister(0)), ArgReg::A(AddressRegister(1))],
        private: false,
    },
    LvoEntry {
        name: "GetPPCState",
        lvo: -90,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetCache68K",
        lvo: -96,
        args: &[
            ArgReg::D(DataRegister(0)),
            ArgReg::A(AddressRegister(0)),
            ArgReg::D(DataRegister(1)),
        ],
        private: false,
    },
    LvoEntry {
        name: "CreatePPCTask",
        lvo: -102,
        args: &[ArgReg::A(AddressRegister(0))],
        private: false,
    },
    LvoEntry {
        name: "CausePPCInterrupt",
        lvo: -108,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "Run68K",
        lvo: -300,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "WaitFor68K",
        lvo: -306,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SPrintF",
        lvo: -312,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "Run68KLowLevel",
        lvo: -318,
        args: &[],
        private: true,
    },
    LvoEntry {
        name: "AllocVecPPC",
        lvo: -324,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreeVecPPC",
        lvo: -330,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CreateTaskPPC",
        lvo: -336,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "DeleteTaskPPC",
        lvo: -342,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindTaskPPC",
        lvo: -348,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "InitSemaphorePPC",
        lvo: -354,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreeSemaphorePPC",
        lvo: -360,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddSemaphorePPC",
        lvo: -366,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemSemaphorePPC",
        lvo: -372,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ObtainSemaphorePPC",
        lvo: -378,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AttemptSemaphorePPC",
        lvo: -384,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ReleaseSemaphorePPC",
        lvo: -390,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindSemaphorePPC",
        lvo: -396,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "InsertPPC",
        lvo: -402,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddHeadPPC",
        lvo: -408,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddTailPPC",
        lvo: -414,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemovePPC",
        lvo: -420,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemHeadPPC",
        lvo: -426,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemTailPPC",
        lvo: -432,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "EnqueuePPC",
        lvo: -438,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindNamePPC",
        lvo: -444,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindTagItemPPC",
        lvo: -450,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "GetTagDataPPC",
        lvo: -456,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "NextTagItemPPC",
        lvo: -462,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AllocSignalPPC",
        lvo: -468,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreeSignalPPC",
        lvo: -474,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetSignalPPC",
        lvo: -480,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SignalPPC",
        lvo: -486,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "WaitPPC",
        lvo: -492,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetTaskPriPPC",
        lvo: -498,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "Signal68K",
        lvo: -504,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetCache",
        lvo: -510,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetExcHandler",
        lvo: -516,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemExcHandler",
        lvo: -522,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "Super",
        lvo: -528,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "User",
        lvo: -534,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetHardware",
        lvo: -540,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ModifyFPExc",
        lvo: -546,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "WaitTime",
        lvo: -552,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ChangeStack",
        lvo: -558,
        args: &[],
        private: true,
    },
    LvoEntry {
        name: "LockTaskList",
        lvo: -564,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "UnLockTaskList",
        lvo: -570,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetExcMMU",
        lvo: -576,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ClearExcMMU",
        lvo: -582,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ChangeMMU",
        lvo: -588,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "GetInfo",
        lvo: -594,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CreateMsgPortPPC",
        lvo: -600,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "DeleteMsgPortPPC",
        lvo: -606,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddPortPPC",
        lvo: -612,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RemPortPPC",
        lvo: -618,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindPortPPC",
        lvo: -624,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "WaitPortPPC",
        lvo: -630,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "PutMsgPPC",
        lvo: -636,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "GetMsgPPC",
        lvo: -642,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ReplyMsgPPC",
        lvo: -648,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreeAllMem",
        lvo: -654,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CopyMemPPC",
        lvo: -660,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AllocXMsgPPC",
        lvo: -666,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreeXMsgPPC",
        lvo: -672,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "PutXMsgPPC",
        lvo: -678,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "GetSysTimePPC",
        lvo: -684,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddTimePPC",
        lvo: -690,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SubTimePPC",
        lvo: -696,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CmpTimePPC",
        lvo: -702,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetReplyPortPPC",
        lvo: -708,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SnoopTask",
        lvo: -714,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "EndSnoopTask",
        lvo: -720,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "GetHALInfo",
        lvo: -726,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetScheduling",
        lvo: -732,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FindTaskByID",
        lvo: -738,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetNiceValue",
        lvo: -744,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "TrySemaphorePPC",
        lvo: -750,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AllocPrivateMem",
        lvo: -756,
        args: &[],
        private: true,
    },
    LvoEntry {
        name: "FreePrivateMem",
        lvo: -762,
        args: &[],
        private: true,
    },
    LvoEntry {
        name: "ResetPPC",
        lvo: -768,
        args: &[],
        private: true,
    },
    LvoEntry {
        name: "NewListPPC",
        lvo: -774,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "SetExceptPPC",
        lvo: -780,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ObtainSemaphoreSharedPPC",
        lvo: -786,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AttemptSemaphoreSharedPPC",
        lvo: -792,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "ProcurePPC",
        lvo: -798,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "VacatePPC",
        lvo: -804,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CauseInterrupt",
        lvo: -810,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "CreatePoolPPC",
        lvo: -816,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "DeletePoolPPC",
        lvo: -822,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AllocPooledPPC",
        lvo: -828,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "FreePooledPPC",
        lvo: -834,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "RawDoFmtPPC",
        lvo: -840,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "PutPublicMsgPPC",
        lvo: -846,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddUniquePortPPC",
        lvo: -852,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "AddUniqueSemaphorePPC",
        lvo: -858,
        args: &[],
        private: false,
    },
    LvoEntry {
        name: "IsExceptionMode",
        lvo: -864,
        args: &[],
        private: false,
    },
];

/// How many arguments a function called from PowerPC code takes, in `r4` and
/// up, and whether it has a result in `r3`. `None` for a name that isn't one.
///
/// The numbers are those of `powerpc_lib.fd`, but for `CreateMsgPortPPC` and
/// `LockTaskList`, which have none in the autodoc; the results are those of
/// `clib/powerpc_protos.h` and, for what isn't in there, of the autodoc, which
/// is also right about the status of `AddSemaphorePPC`.
pub fn ppc_signature(name: &str) -> Option<(usize, bool)> {
    Some(match name {
        "UnLockTaskList" | "SetExcMMU" | "ClearExcMMU" | "FreeAllMem" | "CauseInterrupt"
        | "ResetPPC" => (0, false),
        "Super" | "CreateMsgPortPPC" | "LockTaskList" | "IsExceptionMode" => (0, true),
        "DeleteTaskPPC"
        | "FreeSemaphorePPC"
        | "RemSemaphorePPC"
        | "ObtainSemaphorePPC"
        | "ReleaseSemaphorePPC"
        | "RemovePPC"
        | "FreeSignalPPC"
        | "RemExcHandler"
        | "User"
        | "ModifyFPExc"
        | "ChangeMMU"
        | "GetInfo"
        | "DeleteMsgPortPPC"
        | "AddPortPPC"
        | "RemPortPPC"
        | "ReplyMsgPPC"
        | "FreeXMsgPPC"
        | "GetSysTimePPC"
        | "EndSnoopTask"
        | "GetHALInfo"
        | "SetScheduling"
        | "FreePrivateMem"
        | "NewListPPC"
        | "ObtainSemaphoreSharedPPC"
        | "DeletePoolPPC" => (1, false),
        "AddSemaphorePPC"
        | "ChangeStack"
        | "Run68K"
        | "WaitFor68K"
        | "Run68KLowLevel"
        | "FreeVecPPC"
        | "CreateTaskPPC"
        | "FindTaskPPC"
        | "InitSemaphorePPC"
        | "AttemptSemaphorePPC"
        | "FindSemaphorePPC"
        | "RemHeadPPC"
        | "RemTailPPC"
        | "NextTagItemPPC"
        | "AllocSignalPPC"
        | "WaitPPC"
        | "SetExcHandler"
        | "FindPortPPC"
        | "WaitPortPPC"
        | "GetMsgPPC"
        | "SnoopTask"
        | "FindTaskByID"
        | "AllocPrivateMem"
        | "AttemptSemaphoreSharedPPC"
        | "AddUniquePortPPC"
        | "AddUniqueSemaphorePPC" => (1, true),
        "SPrintF" | "AddHeadPPC" | "AddTailPPC" | "EnqueuePPC" | "SignalPPC" | "Signal68K"
        | "PutMsgPPC" | "PutXMsgPPC" | "AddTimePPC" | "SubTimePPC" | "ProcurePPC" | "VacatePPC" => {
            (2, false)
        }
        "FindNamePPC" | "FindTagItemPPC" | "SetSignalPPC" | "SetTaskPriPPC" | "SetHardware"
        | "WaitTime" | "AllocXMsgPPC" | "CmpTimePPC" | "SetReplyPortPPC" | "SetNiceValue"
        | "TrySemaphorePPC" | "AllocPooledPPC" | "PutPublicMsgPPC" => (2, true),
        "InsertPPC" | "SetCache" | "CopyMemPPC" | "FreePooledPPC" => (3, false),
        "AllocVecPPC" | "GetTagDataPPC" | "SetExceptPPC" | "CreatePoolPPC" => (3, true),
        "RawDoFmtPPC" => (4, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lvos::find_by_name;

    /// The offsets documented by the WarpOS autodoc's callers: vbcc's and
    /// StormC's inline headers, and the calls in real WarpOS programs.
    #[test]
    fn known_offsets() {
        for (name, lvo) in [
            ("RunPPC", -30),
            ("GetCPU", -42),
            ("AllocVec32", -54),
            ("CausePPCInterrupt", -108),
            ("Run68K", FIRST_PPC_LVO),
            ("AllocVecPPC", -324),
            ("ChangeStack", -558),
            ("RawDoFmtPPC", -840),
            ("IsExceptionMode", -864),
        ] {
            let entry = find_by_name(POWERPC_LVOS, name).expect(name);
            assert_eq!(entry.lvo, lvo, "{name}");
        }
    }

    #[test]
    fn each_powerpc_function_and_no_other_has_a_signature() {
        for entry in POWERPC_LVOS {
            assert_eq!(
                ppc_signature(entry.name).is_some(),
                entry.lvo <= FIRST_PPC_LVO,
                "{}",
                entry.name
            );
        }
        for (name, signature) in [
            ("AddSemaphorePPC", (1, true)),
            ("ChangeStack", (1, true)),
            ("ObtainSemaphorePPC", (1, false)),
            ("AllocPooledPPC", (2, true)),
        ] {
            assert_eq!(ppc_signature(name), Some(signature), "{name}");
        }
    }
}
