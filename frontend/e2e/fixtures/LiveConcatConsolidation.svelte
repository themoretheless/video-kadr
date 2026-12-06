<script lang="ts">
 import NestedClipTransfer from '../../src/lib/components/composition/NestedClipTransfer.svelte'
 import {nestedComposition,nestedHistory,undoNestedComposition,redoNestedComposition} from '../../src/lib/state/nestedComposition.svelte'
 import {authState} from '../../src/lib/state/auth.svelte'
 let {token}:{token:string}=$props()
 authState.token=token
</script>
<NestedClipTransfer/>
<button onclick={undoNestedComposition}>Consolidation undo</button><button onclick={redoNestedComposition}>Consolidation redo</button>
<output aria-label="Consolidation history">{nestedHistory.past.length}</output>
<output aria-label="Consolidation error">{nestedHistory.error}</output>
<output aria-label="Consolidation document" style="display:block;overflow-wrap:anywhere;max-height:100px;overflow:auto">{JSON.stringify(nestedComposition.document)}</output>
