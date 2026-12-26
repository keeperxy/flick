---
default: patch
---

# Sharing with downloads allowed starts five seconds sooner

With downloads from other Flicks allowed, the in-app server took five extra seconds to start, because it waited for an answer that could only come after it had started. It now starts right away.
