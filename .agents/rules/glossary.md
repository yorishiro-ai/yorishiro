# Yorishiro glossary

Yorishiro organizes knowledge and access by tenant and workspace.

## Language

**Yorishiro Resource Name (YRN)**:
A stable, qualified identifier for a resource.
Changing a **Display name** does not change the YRN.

**Display name**:
A human-facing label that can change without changing the resource it describes.
`Name` is the reserved key for this label among key-value **Resource tags**.

**Resource tag**:
Metadata attached to a resource for display or organization, separate from its **Yorishiro Resource Name (YRN)**.
A resource tag has a key and a string value.
Template library and marketplace listings use separate categories for classification.

**Identity-based policy**:
A permissions policy attached to an IAM identity, such as a user, group, or role, that defines what that identity can do.
Its `Resource` element selects targets and does not attach the policy to them.

**Resource-based policy**:
A permissions policy defined directly on a resource that specifies which principals can perform which actions on it.
The policy belongs to that resource rather than to a principal.
