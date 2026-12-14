package main

import "slices"

type mobileControl struct {
	capability    string
	native        []string
	requiresInput bool
}

var mobileControls = []mobileControl{
	{capability: mobileInputResumeCapability, native: []string{"session.create.launchId"}, requiresInput: true},
	{mobileModelSelectCapability, []string{mobileModelQuery, mobileNativeModelGet, mobileNativeModelUpdate}, true},
	{mobileEffortCapability, []string{mobileModelQuery, mobileNativeModelGet, mobileNativeModelUpdate, "session.model.update.expectedModel"}, true},
	{mobileCancelCapability, []string{mobileNativeStop}, true},
	{mobileSteerCapability, []string{"session.submit", "session.input_lookup"}, true},
	{mobileContextUsageCapability, []string{mobileNativeModelGet, "session.methods"}, true},
	{mobilePermissionPresetCapability, []string{mobileModelQuery, mobileNativePermissionGet}, true},
	{mobilePermissionUpdateCapability, []string{mobileModelQuery, mobileNativePermissionGet, mobileNativePermissionUpdate}, true},
	{mobileGoalCapability, []string{mobileModelQuery, "session.methods"}, true},
	{capability: mobileArtifactCapability},
	{capability: mobileWorktreeGroupCapability, native: []string{mobileWorktreeListMethod, "session.catalog.workspaces"}},
	{capability: mobileCatalogMergeCapability},
	{capability: mobileAttachmentCapability, native: []string{mobileNativeUploadMethod}, requiresInput: true},
	{capability: mobileApprovalCapability, native: []string{"session.attach.mobile.approvals"}, requiresInput: true},
	{capability: mobileHistoryResumeCapability, native: []string{mobileHistoryForwardFeature}},
	{capability: mobileQuestionCapability, native: []string{"session.attach.mobile.questions", "session.methods"}, requiresInput: true},
	{capability: mobileForkCapability, native: []string{"session.fork", mobileForkResolve}, requiresInput: true},
	{capability: mobileForkAnchorCapability, native: []string{"session.fork", mobileForkResolve}, requiresInput: true},
	{capability: mobileCreatePreferencesCapability, native: []string{"session.create", mobileModelQuery}, requiresInput: true},
	{capability: mobileCreateWorktreeCapability, native: []string{"session.create.worktree", mobileWorktreeListMethod, "session.catalog.workspaces"}, requiresInput: true},
	{capability: mobileSessionToolsCapability, native: []string{"session.methods"}, requiresInput: true},
	{capability: mobileAttentionCapability, native: []string{"session.attention.list"}},
	{capability: mobileDirectoriesCapability, native: []string{"workspace.files.directories"}},
}

func negotiateMobileControls(request, features []string, input bool) []string {
	var negotiated []string
	for _, control := range mobileControls {
		if (control.requiresInput && !input) || !slices.Contains(request, control.capability) {
			continue
		}
		if control.capability == mobileForkAnchorCapability && !slices.Contains(request, mobileForkCapability) {
			continue
		}
		if control.capability == mobileEffortCapability && !slices.Contains(request, mobileModelSelectCapability) {
			continue
		}
		if control.capability == mobileCreateWorktreeCapability && !slices.Contains(request, mobileWorktreeGroupCapability) {
			continue
		}
		ready := true
		if features != nil {
			for _, method := range control.native {
				if !slices.Contains(features, method) {
					ready = false
					break
				}
			}
		}
		if ready {
			negotiated = append(negotiated, control.capability)
		}
	}
	return negotiated
}
