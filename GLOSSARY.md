# edge-kvm

Domain language for edge-kvm's computer-to-computer and phone-connected KVM behavior.

## Language

**Video view**:
A phone-facing view of one computer's display within a **Phone session**, with its own identity and lifetime.
_Avoid_: Remote video session, video egress

**Phone session**:
An authenticated relationship between a paired phone and a computer through which the phone uses that computer's shared capabilities.
_Avoid_: Video session

**Display acknowledgement**:
A cumulative confirmation within a **Video view** that the phone has displayed all frames through a given frame identity. It is distinct from transport delivery reports.
_Avoid_: UDP acknowledgement, delivery acknowledgement

**In flight**:
The state of frames in a **Video view** that have been sent but are still awaiting **Display acknowledgement**.
_Avoid_: Unacknowledged, when display progress is meant
